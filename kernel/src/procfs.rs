//! Bounded, read-only Linux `/proc` compatibility layer.
//!
//! The native FerrumOS VFS is a dynamically grown node cache.  Materializing
//! Linux `/proc` files there would consume nodes, leave stale content behind
//! and expose data that no longer matches the live task.  This module instead
//! resolves a small, explicit path set to a [`Entry`] and generates its
//! contents on every read from live scheduler, credential, fd-table, PMM,
//! mount and CPU state.
//!
//! An open `/proc` file is an `fdtable::OpenFile` of kind [`FD_PROCFS`].  Its
//! `pipe` byte carries the entry class and its `node` word carries the target
//! pid (or is zero).  No VFS node, heap object or per-open buffer is created:
//! reads are generated into a bounded caller-provided stack buffer.
//!
//! This is deliberately not a general procfs.  Unknown `/proc` paths return
//! `ENOENT`; namespaces and cgroups are not implemented.  `cmdline` and
//! `environ` are served from a bounded per-task copy of the exec vectors (see
//! `sched::ExecArgs`), not from the live user stack.  The writable files are
//! `comm`, `oom_score_adj`, the UTS
//! `/proc/sys/kernel/{hostname,domainname}` leaves and the global
//! `/proc/sys/kernel/randomize_va_space` ASLR switch; every other sysctl is a
//! read-only limit.  See `docs/LINUX_ABI.md`.

use core::fmt;

use crate::sched;
use crate::sched::fdtable;

/// File-description kind owned by this module.  It is above every
/// `pipe::FD_*`, `net::FD_SOCKET` and console pseudo-kind, and the fdtable
/// release path has no side effects for it (there is nothing to release).
pub const FD_PROCFS: u8 = 0x20;

const ENOENT: i64 = -2;
const ESRCH: i64 = -3;
const EIO: i64 = -5;
const EINVAL: i64 = -22;
const EACCES: i64 = -13;
const EPERM: i64 = -1;
const EISDIR: i64 = -21;
const EBADF: i64 = -9;

/// Entry classes carried in `OpenFile::pipe`.
const K_STATUS: u8 = 1;
const K_STAT: u8 = 2;
const K_STATM: u8 = 3;
const K_CMDLINE: u8 = 4;
const K_MAPS: u8 = 5;
const K_MEMINFO: u8 = 6;
const K_CPUINFO: u8 = 7;
const K_VERSION: u8 = 8;
const K_UPTIME: u8 = 9;
const K_LOADAVG: u8 = 10;
const K_MOUNTS: u8 = 11;
const K_LIMITS: u8 = 12;
const K_FD_DIR: u8 = 13;
const K_FD_LINK: u8 = 14;
const K_EXE_LINK: u8 = 15;
const K_CWD_LINK: u8 = 16;
const K_ROOT_LINK: u8 = 17;

/// Exposed so `linux.rs` can special-case the one synthetic link Linux lets a
/// process open through (`/proc/self/exe`).
pub const EXE_LINK: u8 = K_EXE_LINK;
const K_MOUNTINFO: u8 = 18;
const K_FILESYSTEMS: u8 = 19;
const K_PROC_STAT: u8 = 20;
const K_PAGECACHE: u8 = 21;
// `/proc/ffs2stat`: live per-mount FFS2 generation/sequence/batching.  It must
// not reuse 22, which is `K_NET_DEV`; a duplicate would shadow `/proc/net/dev`
// in the path-copy match and resolve it to the wrong `/proc` entry.
const K_FFS2STAT: u8 = 140;
const K_NET_DEV: u8 = 22;
const K_NET_IF_INET6: u8 = 23;
const K_NET_TCP: u8 = 24;
const K_NET_ROUTE: u8 = 25;
const K_NET_ARP: u8 = 26;
const K_NET_DIR: u8 = 27;
const K_NET_TCP6: u8 = 28;
const K_NET_UDP: u8 = 29;
const K_NET_UDP6: u8 = 30;
const K_NET_UNIX: u8 = 31;
const K_DISKSTATS: u8 = 32;
const K_PARTITIONS: u8 = 33;
const K_SYS_DIR: u8 = 34;
const K_SYS_KERNEL_DIR: u8 = 35;
const K_SYS_KERNEL_HOSTNAME: u8 = 36;
const K_SYS_KERNEL_OSTYPE: u8 = 37;
const K_SYS_KERNEL_OSRELEASE: u8 = 38;
const K_SYS_KERNEL_VERSION: u8 = 39;
const K_SYS_KERNEL_PID_MAX: u8 = 40;
const K_SYS_KERNEL_THREADS_MAX: u8 = 41;
const K_SYS_KERNEL_RANDOM_DIR: u8 = 42;
const K_SYS_KERNEL_RANDOM_BOOT_ID: u8 = 43;
const K_SYS_VM_DIR: u8 = 44;
const K_SYS_VM_OVERCOMMIT: u8 = 45;
const K_SYS_FS_DIR: u8 = 46;
const K_SYS_FS_FILE_MAX: u8 = 47;
const K_IO: u8 = 48;
const K_WCHAN: u8 = 49;
const K_SMAPS_ROLLUP: u8 = 50;
// `environ` follows the concurrent `io`/`wchan`/`smaps_rollup` additions
// (48..50).  New classes take 51 and above.
const K_ENVIRON: u8 = 51;
// Directory and per-pid surfaces added by the procfs completion pass.
const K_ROOT_DIR: u8 = 52;
const K_PID_DIR: u8 = 53;
const K_TASK_DIR: u8 = 54;
const K_NS_DIR: u8 = 55;
const K_NS_LINK: u8 = 56;
const K_FDINFO_DIR: u8 = 57;
const K_FDINFO: u8 = 58;
const K_COMM: u8 = 59;
const K_SMAPS: u8 = 60;
const K_CGROUP: u8 = 61;
const K_MODULES: u8 = 62;
const K_DEVICES: u8 = 63;
const K_MISC: u8 = 64;
const K_SWAPS: u8 = 65;
const K_VMSTAT: u8 = 66;
const K_NET_PROTOCOLS: u8 = 67;
const K_NET_SNMP: u8 = 68;
const K_NET_NETLINK: u8 = 69;
const K_NET_PACKET: u8 = 70;
const K_NET_RAW: u8 = 71;
const K_NET_IGMP: u8 = 72;
// `/proc/net/snmp{,6}`: per-protocol counters.  Every counter reported there
// is read from a subsystem that maintains it (TCP/UDP/UNIX populations, the
// IPv4 fragmenter, the IPv6 receive path); rows this stack does not account
// for are omitted, not printed as zero.
const K_NET_SNMP6: u8 = 139;
const K_SYS_KERNEL_RANDOM_UUID: u8 = 73;
const K_SYS_KERNEL_RANDOM_ENTROPY: u8 = 74;
const K_SYS_NET_DIR: u8 = 75;
// Per-task views added by the ABI-completeness pass.
const K_CHILDREN: u8 = 76;
const K_SCHED: u8 = 77;
const K_STACK: u8 = 78;
// System-wide interrupt and deferred-work views.
const K_INTERRUPTS: u8 = 79;
const K_SOFTIRQS: u8 = 80;
// Read-only `/proc/sys` leaves that report a limit the kernel really enforces.
const K_SYS_KERNEL_DOMAINNAME: u8 = 81;
const K_SYS_KERNEL_SHMMAX: u8 = 82;
const K_SYS_KERNEL_SHMMNI: u8 = 83;
const K_SYS_KERNEL_MSGMAX: u8 = 84;
const K_SYS_KERNEL_MSGMNB: u8 = 85;
const K_SYS_KERNEL_MSGMNI: u8 = 86;
const K_SYS_KERNEL_SEM: u8 = 87;
const K_SYS_KERNEL_SEMMNI: u8 = 88;
const K_SYS_KERNEL_SEMMSL: u8 = 89;
const K_SYS_KERNEL_SEMOPM: u8 = 90;
const K_SYS_KERNEL_SEMMNS: u8 = 91;
const K_SYS_KERNEL_SCHED_CHILD_RUNS_FIRST: u8 = 92;
const K_SYS_KERNEL_SCHED_AUTOGROUP: u8 = 93;
const K_SYS_KERNEL_NUMA_BALANCING: u8 = 94;
const K_SYS_KERNEL_PANIC: u8 = 95;
const K_SYS_KERNEL_PANIC_ON_OOPS: u8 = 96;
const K_SYS_KERNEL_PRINT_FATAL_SIGNALS: u8 = 97;
const K_SYS_KERNEL_DMESG_RESTRICT: u8 = 98;
const K_SYS_FS_FILE_NR: u8 = 99;
const K_SYS_FS_INODE_NR: u8 = 100;
const K_SYS_FS_INODE_MAX: u8 = 101;
const K_SYS_FS_NR_OPEN: u8 = 102;
const K_SYS_FS_OVERFLOWUID: u8 = 103;
const K_SYS_FS_OVERFLOWGID: u8 = 104;
const K_SYS_FS_INOTIFY_DIR: u8 = 105;
const K_SYS_FS_INOTIFY_WATCHES: u8 = 106;
const K_SYS_FS_INOTIFY_INSTANCES: u8 = 107;
const K_SYS_FS_INOTIFY_QUEUED: u8 = 108;
const K_SYS_VM_MAX_MAP_COUNT: u8 = 109;
const K_SYS_VM_MMAP_MIN_ADDR: u8 = 110;
const K_SYS_VM_MIN_FREE_KBYTES: u8 = 111;
const K_SYS_VM_NR_HUGEPAGES: u8 = 112;
const K_SYS_NET_CORE_DIR: u8 = 113;
const K_SYS_NET_CORE_SOMAXCONN: u8 = 114;
const K_SYS_NET_IPV4_DIR: u8 = 115;
const K_SYS_NET_IPV4_PORT_RANGE: u8 = 116;
const K_SYS_NET_IPV4_FORWARD: u8 = 117;
const K_SYS_NET_IPV4_DEFAULT_TTL: u8 = 118;
const K_SYS_NET_IPV4_SYNCOOKIES: u8 = 119;
const K_SYS_NET_IPV4_FIN_TIMEOUT: u8 = 120;
const K_SYS_NET_IPV6_DIR: u8 = 121;
const K_SYS_NET_IPV6_CONF_DIR: u8 = 122;
const K_SYS_NET_IPV6_ALL_DIR: u8 = 123;
const K_SYS_NET_IPV6_DISABLE: u8 = 124;
const K_SYS_NET_IPV6_FORWARDING: u8 = 125;
const K_SYS_FS_MQUEUE_DIR: u8 = 126;
const K_SYS_FS_MQUEUE_MSG_MAX: u8 = 127;
const K_SYS_FS_MQUEUE_MSGSIZE_MAX: u8 = 128;
const K_SYS_FS_MQUEUE_QUEUES_MAX: u8 = 129;
// Per-task Linux files whose backing state already existed.
const K_AUXV: u8 = 130;
const K_PERSONALITY: u8 = 131;
const K_OOM_SCORE_ADJ: u8 = 132;
const K_SYS_KERNEL_CAP_LAST_CAP: u8 = 133;
// Socket-family accounting used by `/proc/net/sockstat{,6}`.  The two files
// are separate from `/proc/net/protocols`: tools such as `ss`, node_exporter
// and `netstat -s` read the sockstat names and column order directly.
const K_SOCKSTAT: u8 = 134;
const K_SOCKSTAT6: u8 = 135;
// Per-task scheduler accounting and the root cpuset view.  `schedstat` is
// backed by the dispatch/run-delay stamps the scheduler maintains; `cpuset`
// reports the root cpuset's online CPU set (there is no cpuset cgroup
// hierarchy, so the root set is the real answer, not the affinity mask).
const K_SCHEDSTAT: u8 = 136;
const K_CPUSET: u8 = 137;
// `/proc/sys/kernel/randomize_va_space`: the global ASLR switch the exec path
// consults.  Only the levels this kernel implements are accepted.
const K_SYS_KERNEL_RANDOMIZE_VA_SPACE: u8 = 138;

/// Longest `/proc` path this layer accepts.  Linux paths are bounded by the
/// 4 KiB user path buffer; proc names are much shorter, and a smaller bound
/// keeps the parser trivially bounded.
const PROC_PATH_MAX: usize = 256;

const PAGE: u64 = 4096;
const SIGCHLD: u64 = 17;

/// A resolved synthetic object.  `pid` is the task whose state is reported
/// (zero for system-wide files), `arg` is the descriptor for `fd/N`.
#[derive(Clone, Copy)]
pub struct Entry {
    pub kind: u8,
    pub pid: u32,
    pub arg: u32,
}

impl Entry {
    const fn new(kind: u8, pid: u32) -> Self {
        Entry { kind, pid, arg: 0 }
    }
}

/// Reconstruct the entry behind an already-open proc file.  `node` is the
/// target pid and `arg` is the descriptor for the `fd`/`fdinfo` classes, so
/// an open description names the same object after the table slot moves.
/// `kind` is the `OpenFile::pipe` object id, `u16` since the widening,
/// narrowed to the compact file class here: no /proc class is ever above
/// K_SOCKSTAT6, so the narrowing is lossless.
pub fn entry_of_open(kind: u16, node: u32, arg: u32) -> Entry {
    Entry {
        kind: kind as u8,
        pid: node,
        arg,
    }
}

fn parse_u32(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 10 {
        return None;
    }
    let mut v: u32 = 0;
    for &b in s.as_bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

fn task_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe { sched::task_mut(pid).is_some() }
}

pub fn self_pid() -> u32 {
    sched::current_tgid()
}

/// Match `/proc/<pid>/<rest>`, `/proc/self/<rest>`, `/proc/thread-self` and
/// the task/ns/fdinfo subdirectories.  `pid` in an [`Entry`] is always a raw
/// task-slot id, which is both the Linux tid and (for a leader) the tgid.
fn resolve_pid_path(path: &str) -> Option<Entry> {
    let rest = path.strip_prefix("/proc/")?;
    if rest == "thread-self" {
        let tid = sched::current_tid();
        if tid == 0 || !task_exists(tid) {
            return None;
        }
        return Some(Entry::new(K_PID_DIR, tid));
    }
    let (pid_s, tail) = match rest.split_once('/') {
        Some((p, t)) => (p, t),
        None => (rest, ""),
    };
    let pid = if pid_s == "self" {
        self_pid()
    } else if pid_s == "thread-self" {
        sched::current_tid()
    } else {
        parse_u32(pid_s)?
    };
    if pid == 0 || !task_exists(pid) {
        return None;
    }
    let is_self = pid == self_pid() || pid == sched::current_tid();
    let entry = match tail {
        "" => Some(Entry::new(K_PID_DIR, pid)),
        "task" => Some(Entry::new(K_TASK_DIR, pid)),
        "ns" => Some(Entry::new(K_NS_DIR, pid)),
        "fd" => Some(Entry::new(K_FD_DIR, pid)),
        "fdinfo" => Some(Entry::new(K_FDINFO_DIR, pid)),
        "status" => Some(Entry::new(K_STATUS, pid)),
        "stat" => Some(Entry::new(K_STAT, pid)),
        "statm" => Some(Entry::new(K_STATM, pid)),
        "auxv" => Some(Entry::new(K_AUXV, pid)),
        "personality" => Some(Entry::new(K_PERSONALITY, pid)),
        "oom_score_adj" => Some(Entry::new(K_OOM_SCORE_ADJ, pid)),
        "cmdline" => Some(Entry::new(K_CMDLINE, pid)),
        "environ" => Some(Entry::new(K_ENVIRON, pid)),
        "comm" => Some(Entry::new(K_COMM, pid)),
        "io" => Some(Entry::new(K_IO, pid)),
        "wchan" => Some(Entry::new(K_WCHAN, pid)),
        "smaps" => Some(Entry::new(K_SMAPS, pid)),
        "smaps_rollup" => Some(Entry::new(K_SMAPS_ROLLUP, pid)),
        "maps" => Some(Entry::new(K_MAPS, pid)),
        "limits" => Some(Entry::new(K_LIMITS, pid)),
        "cgroup" => Some(Entry::new(K_CGROUP, pid)),
        "children" => Some(Entry::new(K_CHILDREN, pid)),
        "sched" => Some(Entry::new(K_SCHED, pid)),
        "schedstat" => Some(Entry::new(K_SCHEDSTAT, pid)),
        "cpuset" => Some(Entry::new(K_CPUSET, pid)),
        "stack" => Some(Entry::new(K_STACK, pid)),
        "mounts" | "mountinfo" => Some(Entry::new(
            if tail == "mounts" { K_MOUNTS } else { K_MOUNTINFO },
            pid,
        )),
        "net" => net_entry("", pid),
        "exe" if is_self => Some(Entry::new(K_EXE_LINK, pid)),
        "cwd" => Some(Entry::new(K_CWD_LINK, pid)),
        "root" => Some(Entry::new(K_ROOT_LINK, pid)),
        _ => {
            // `/proc/<pid>/net/...` is a per-network-namespace view.  This
            // kernel has one network namespace, so the rows are the same as
            // `/proc/net/...`; the target's pid only changes the owner and the
            // open-description generation pin.
            if let Some(sub) = tail.strip_prefix("net/") {
                return net_entry(sub, pid);
            }
            if let Some(tid_s) = tail.strip_prefix("task/") {
                let (tid_s, sub) = match tid_s.split_once('/') {
                    Some((t, s)) => (t, s),
                    None => (tid_s, ""),
                };
                let tid = parse_u32(tid_s)?;
                let leader = unsafe { task_ptr(pid) };
                if leader.is_null() || !task_exists(tid) {
                    return None;
                }
                let tgid = unsafe { (*leader).tgid };
                let target = unsafe { task_ptr(tid) };
                if target.is_null() || unsafe { (*target).tgid } != tgid {
                    return None;
                }
                if sub.is_empty() {
                    return Some(Entry::new(K_PID_DIR, tid));
                }
                return resolve_pid_file(tid, sub);
            }
            if let Some(fd_s) = tail.strip_prefix("fd/") {
                let fd = parse_u32(fd_s)?;
                if fd >= fdtable::FD_HARD_MAX {
                    return None;
                }
                let table = unsafe { task_fd_table(pid) };
                if table.is_null() || !unsafe { fdtable::is_valid(table, fd as i32) } {
                    return None;
                }
                return Some(Entry { kind: K_FD_LINK, pid, arg: fd });
            }
            if let Some(fd_s) = tail.strip_prefix("fdinfo/") {
                let fd = parse_u32(fd_s)?;
                if fd >= fdtable::FD_HARD_MAX {
                    return None;
                }
                let table = unsafe { task_fd_table(pid) };
                if table.is_null() || !unsafe { fdtable::is_valid(table, fd as i32) } {
                    return None;
                }
                return Some(Entry { kind: K_FDINFO, pid, arg: fd });
            }
            if let Some(kind_s) = tail.strip_prefix("ns/") {
                let kind = match kind_s {
                    "mnt" => 0,
                    "uts" => 1,
                    "pid" => 2,
                    "ipc" => 3,
                    _ => return None,
                };
                return Some(Entry { kind: K_NS_LINK, pid, arg: kind });
            }
            None
        }
    };
    entry
}

/// Resolve one of the regular files below `/proc/<tid>/`.
fn resolve_pid_file(pid: u32, tail: &str) -> Option<Entry> {
    if tail == "net" {
        return net_entry("", pid);
    }
    if let Some(sub) = tail.strip_prefix("net/") {
        return net_entry(sub, pid);
    }
    let kind = match tail {
        "status" => K_STATUS,
        "stat" => K_STAT,
        "statm" => K_STATM,
        "auxv" => K_AUXV,
        "personality" => K_PERSONALITY,
        "oom_score_adj" => K_OOM_SCORE_ADJ,
        "cmdline" => K_CMDLINE,
        "environ" => K_ENVIRON,
        "comm" => K_COMM,
        "io" => K_IO,
        "wchan" => K_WCHAN,
        "smaps" => K_SMAPS,
        "smaps_rollup" => K_SMAPS_ROLLUP,
        "maps" => K_MAPS,
        "limits" => K_LIMITS,
        "cgroup" => K_CGROUP,
        "children" => K_CHILDREN,
        "sched" => K_SCHED,
        "schedstat" => K_SCHEDSTAT,
        "cpuset" => K_CPUSET,
        "stack" => K_STACK,
        "mounts" => K_MOUNTS,
        "mountinfo" => K_MOUNTINFO,
        "cwd" => K_CWD_LINK,
        "root" => K_ROOT_LINK,
        _ => return None,
    };
    Some(Entry { kind, pid, arg: 0 })
}

/// Resolve one entry below `/proc/net` (or `/proc/<pid>/net`, which reads the
/// same single network namespace with the target task as the owner).  Keeping
/// the name table in one place is what makes the system-wide and per-task
/// views agree; duplicating it was how `/proc/self/net` went missing.
fn net_entry(tail: &str, pid: u32) -> Option<Entry> {
    let kind = match tail {
        "" => K_NET_DIR,
        "dev" => K_NET_DEV,
        "if_inet6" => K_NET_IF_INET6,
        "tcp" => K_NET_TCP,
        "tcp6" => K_NET_TCP6,
        "udp" => K_NET_UDP,
        "udp6" => K_NET_UDP6,
        "unix" => K_NET_UNIX,
        "route" => K_NET_ROUTE,
        "arp" => K_NET_ARP,
        "protocols" => K_NET_PROTOCOLS,
        "sockstat" => K_SOCKSTAT,
        "sockstat6" => K_SOCKSTAT6,
        "netlink" => K_NET_NETLINK,
        "packet" => K_NET_PACKET,
        "raw" => K_NET_RAW,
        "raw6" => K_NET_RAW,
        "igmp" => K_NET_IGMP,
        "snmp" => K_NET_SNMP,
        "snmp6" => K_NET_SNMP6,
        _ => return None,
    };
    let arg = if tail == "raw6" { 1 } else { 0 };
    Some(Entry { kind, pid, arg })
}

/// Resolve a supported read-only `/proc` path.  `None` means the path is not
/// part of the implemented surface (the caller maps it to `ENOENT`).
pub fn resolve(path: &str) -> Option<Entry> {
    if path.len() > PROC_PATH_MAX {
        return None;
    }
    // `/proc/net` and every table below it.  A per-task view resolves through
    // `resolve_pid_path` and only differs in the owner/generation pin.
    if path == "/proc/net" {
        return net_entry("", 0);
    }
    if let Some(tail) = path.strip_prefix("/proc/net/") {
        return net_entry(tail, 0);
    }
    match path {
        "/proc" => return Some(Entry::new(K_ROOT_DIR, 0)),
        "/proc/meminfo" => return Some(Entry::new(K_MEMINFO, 0)),
        "/proc/cpuinfo" => return Some(Entry::new(K_CPUINFO, 0)),
        "/proc/version" => return Some(Entry::new(K_VERSION, 0)),
        "/proc/uptime" => return Some(Entry::new(K_UPTIME, 0)),
        "/proc/loadavg" => return Some(Entry::new(K_LOADAVG, 0)),
        "/proc/mounts" => return Some(Entry::new(K_MOUNTS, 0)),
        "/proc/filesystems" => return Some(Entry::new(K_FILESYSTEMS, 0)),
        "/proc/stat" => return Some(Entry::new(K_PROC_STAT, 0)),
        "/proc/pagecache" => return Some(Entry::new(K_PAGECACHE, 0)),
        "/proc/ffs2stat" => return Some(Entry::new(K_FFS2STAT, 0)),
        "/proc/diskstats" => return Some(Entry::new(K_DISKSTATS, 0)),
        "/proc/partitions" => return Some(Entry::new(K_PARTITIONS, 0)),
        "/proc/devices" => return Some(Entry::new(K_DEVICES, 0)),
        "/proc/misc" => return Some(Entry::new(K_MISC, 0)),
        "/proc/modules" => return Some(Entry::new(K_MODULES, 0)),
        "/proc/swaps" => return Some(Entry::new(K_SWAPS, 0)),
        "/proc/vmstat" => return Some(Entry::new(K_VMSTAT, 0)),
        "/proc/interrupts" => return Some(Entry::new(K_INTERRUPTS, 0)),
        "/proc/softirqs" => return Some(Entry::new(K_SOFTIRQS, 0)),
        // Read-only `/proc/sys`.  Linux exposes these through a writable sysctl
        // tree; here they report the live values and a write is refused by
        // `open_proc_file` (EACCES), which is honest rather than silently
        // accepting a change that would not take effect.
        "/proc/sys" => return Some(Entry::new(K_SYS_DIR, 0)),
        "/proc/sys/kernel" => return Some(Entry::new(K_SYS_KERNEL_DIR, 0)),
        "/proc/sys/kernel/hostname" => return Some(Entry::new(K_SYS_KERNEL_HOSTNAME, 0)),
        "/proc/sys/kernel/domainname" => {
            return Some(Entry::new(K_SYS_KERNEL_DOMAINNAME, 0))
        }
        "/proc/sys/kernel/ostype" => return Some(Entry::new(K_SYS_KERNEL_OSTYPE, 0)),
        "/proc/sys/kernel/osrelease" => return Some(Entry::new(K_SYS_KERNEL_OSRELEASE, 0)),
        "/proc/sys/kernel/version" => return Some(Entry::new(K_SYS_KERNEL_VERSION, 0)),
        "/proc/sys/kernel/pid_max" => return Some(Entry::new(K_SYS_KERNEL_PID_MAX, 0)),
        "/proc/sys/kernel/threads-max" => return Some(Entry::new(K_SYS_KERNEL_THREADS_MAX, 0)),
        "/proc/sys/kernel/cap_last_cap" => {
            return Some(Entry::new(K_SYS_KERNEL_CAP_LAST_CAP, 0))
        }
        // SysV IPC and POSIX queue limits.  Each value is the constant the
        // corresponding syscall enforces (see sysv_ipc.rs / mqueue.rs), not a
        // Linux default copied from a manual page.
        "/proc/sys/kernel/shmmax" => return Some(Entry::new(K_SYS_KERNEL_SHMMAX, 0)),
        "/proc/sys/kernel/shmmni" => return Some(Entry::new(K_SYS_KERNEL_SHMMNI, 0)),
        "/proc/sys/kernel/msgmax" => return Some(Entry::new(K_SYS_KERNEL_MSGMAX, 0)),
        "/proc/sys/kernel/msgmnb" => return Some(Entry::new(K_SYS_KERNEL_MSGMNB, 0)),
        "/proc/sys/kernel/msgmni" => return Some(Entry::new(K_SYS_KERNEL_MSGMNI, 0)),
        "/proc/sys/kernel/sem" => return Some(Entry::new(K_SYS_KERNEL_SEM, 0)),
        "/proc/sys/kernel/semmni" => return Some(Entry::new(K_SYS_KERNEL_SEMMNI, 0)),
        "/proc/sys/kernel/semmsl" => return Some(Entry::new(K_SYS_KERNEL_SEMMSL, 0)),
        "/proc/sys/kernel/semopm" => return Some(Entry::new(K_SYS_KERNEL_SEMOPM, 0)),
        "/proc/sys/kernel/semmns" => return Some(Entry::new(K_SYS_KERNEL_SEMMNS, 0)),
        "/proc/sys/kernel/sched_child_runs_first" => {
            return Some(Entry::new(K_SYS_KERNEL_SCHED_CHILD_RUNS_FIRST, 0))
        }
        "/proc/sys/kernel/sched_autogroup_enabled" => {
            return Some(Entry::new(K_SYS_KERNEL_SCHED_AUTOGROUP, 0))
        }
        "/proc/sys/kernel/numa_balancing" => {
            return Some(Entry::new(K_SYS_KERNEL_NUMA_BALANCING, 0))
        }
        "/proc/sys/kernel/panic" => return Some(Entry::new(K_SYS_KERNEL_PANIC, 0)),
        "/proc/sys/kernel/panic_on_oops" => {
            return Some(Entry::new(K_SYS_KERNEL_PANIC_ON_OOPS, 0))
        }
        "/proc/sys/kernel/print-fatal-signals" => {
            return Some(Entry::new(K_SYS_KERNEL_PRINT_FATAL_SIGNALS, 0))
        }
        "/proc/sys/kernel/dmesg_restrict" => {
            return Some(Entry::new(K_SYS_KERNEL_DMESG_RESTRICT, 0))
        }
        "/proc/sys/kernel/randomize_va_space" => {
            return Some(Entry::new(K_SYS_KERNEL_RANDOMIZE_VA_SPACE, 0))
        }
        "/proc/sys/kernel/random" => return Some(Entry::new(K_SYS_KERNEL_RANDOM_DIR, 0)),
        "/proc/sys/kernel/random/boot_id" => {
            return Some(Entry::new(K_SYS_KERNEL_RANDOM_BOOT_ID, 0))
        }
        "/proc/sys/kernel/random/uuid" => {
            return Some(Entry::new(K_SYS_KERNEL_RANDOM_UUID, 0))
        }
        "/proc/sys/kernel/random/entropy_avail" => {
            return Some(Entry::new(K_SYS_KERNEL_RANDOM_ENTROPY, 0))
        }
        "/proc/sys/net" => return Some(Entry::new(K_SYS_NET_DIR, 0)),
        "/proc/sys/vm" => return Some(Entry::new(K_SYS_VM_DIR, 0)),
        "/proc/sys/vm/overcommit_memory" => {
            return Some(Entry::new(K_SYS_VM_OVERCOMMIT, 0))
        }
        "/proc/sys/vm/max_map_count" => {
            return Some(Entry::new(K_SYS_VM_MAX_MAP_COUNT, 0))
        }
        "/proc/sys/vm/mmap_min_addr" => {
            return Some(Entry::new(K_SYS_VM_MMAP_MIN_ADDR, 0))
        }
        "/proc/sys/vm/min_free_kbytes" => {
            return Some(Entry::new(K_SYS_VM_MIN_FREE_KBYTES, 0))
        }
        "/proc/sys/vm/nr_hugepages" => {
            return Some(Entry::new(K_SYS_VM_NR_HUGEPAGES, 0))
        }
        "/proc/sys/fs" => return Some(Entry::new(K_SYS_FS_DIR, 0)),
        "/proc/sys/fs/file-max" => return Some(Entry::new(K_SYS_FS_FILE_MAX, 0)),
        "/proc/sys/fs/file-nr" => return Some(Entry::new(K_SYS_FS_FILE_NR, 0)),
        "/proc/sys/fs/inode-nr" => return Some(Entry::new(K_SYS_FS_INODE_NR, 0)),
        "/proc/sys/fs/inode-max" => return Some(Entry::new(K_SYS_FS_INODE_MAX, 0)),
        "/proc/sys/fs/nr_open" => return Some(Entry::new(K_SYS_FS_NR_OPEN, 0)),
        "/proc/sys/fs/overflowuid" => return Some(Entry::new(K_SYS_FS_OVERFLOWUID, 0)),
        "/proc/sys/fs/overflowgid" => return Some(Entry::new(K_SYS_FS_OVERFLOWGID, 0)),
        "/proc/sys/fs/inotify" => return Some(Entry::new(K_SYS_FS_INOTIFY_DIR, 0)),
        "/proc/sys/fs/inotify/max_user_watches" => {
            return Some(Entry::new(K_SYS_FS_INOTIFY_WATCHES, 0))
        }
        "/proc/sys/fs/inotify/max_user_instances" => {
            return Some(Entry::new(K_SYS_FS_INOTIFY_INSTANCES, 0))
        }
        "/proc/sys/fs/inotify/max_queued_events" => {
            return Some(Entry::new(K_SYS_FS_INOTIFY_QUEUED, 0))
        }
        "/proc/sys/fs/mqueue" => return Some(Entry::new(K_SYS_FS_MQUEUE_DIR, 0)),
        "/proc/sys/fs/mqueue/msg_max" => {
            return Some(Entry::new(K_SYS_FS_MQUEUE_MSG_MAX, 0))
        }
        "/proc/sys/fs/mqueue/msgsize_max" => {
            return Some(Entry::new(K_SYS_FS_MQUEUE_MSGSIZE_MAX, 0))
        }
        "/proc/sys/fs/mqueue/queues_max" => {
            return Some(Entry::new(K_SYS_FS_MQUEUE_QUEUES_MAX, 0))
        }
        "/proc/sys/net/core" => return Some(Entry::new(K_SYS_NET_CORE_DIR, 0)),
        "/proc/sys/net/core/somaxconn" => {
            return Some(Entry::new(K_SYS_NET_CORE_SOMAXCONN, 0))
        }
        "/proc/sys/net/ipv4" => return Some(Entry::new(K_SYS_NET_IPV4_DIR, 0)),
        "/proc/sys/net/ipv4/ip_local_port_range" => {
            return Some(Entry::new(K_SYS_NET_IPV4_PORT_RANGE, 0))
        }
        "/proc/sys/net/ipv4/ip_forward" => {
            return Some(Entry::new(K_SYS_NET_IPV4_FORWARD, 0))
        }
        "/proc/sys/net/ipv4/ip_default_ttl" => {
            return Some(Entry::new(K_SYS_NET_IPV4_DEFAULT_TTL, 0))
        }
        "/proc/sys/net/ipv4/tcp_syncookies" => {
            return Some(Entry::new(K_SYS_NET_IPV4_SYNCOOKIES, 0))
        }
        "/proc/sys/net/ipv4/tcp_fin_timeout" => {
            return Some(Entry::new(K_SYS_NET_IPV4_FIN_TIMEOUT, 0))
        }
        "/proc/sys/net/ipv6" => return Some(Entry::new(K_SYS_NET_IPV6_DIR, 0)),
        "/proc/sys/net/ipv6/conf" => return Some(Entry::new(K_SYS_NET_IPV6_CONF_DIR, 0)),
        "/proc/sys/net/ipv6/conf/all" => {
            return Some(Entry::new(K_SYS_NET_IPV6_ALL_DIR, 0))
        }
        "/proc/sys/net/ipv6/conf/all/disable_ipv6" => {
            return Some(Entry::new(K_SYS_NET_IPV6_DISABLE, 0))
        }
        "/proc/sys/net/ipv6/conf/all/forwarding" => {
            return Some(Entry::new(K_SYS_NET_IPV6_FORWARDING, 0))
        }
        _ => {}
    }
    resolve_pid_path(path)
}

/// True for `/proc` itself and every path below it.  The Linux open/stat
/// hooks use this to keep unknown proc paths away from the VFS (which must
/// never return stale data for them).
pub fn is_proc_path(path: &str) -> bool {
    path == "/proc" || path.starts_with("/proc/")
}

pub fn is_dir(e: Entry) -> bool {
    e.kind == K_ROOT_DIR
        || e.kind == K_PID_DIR
        || e.kind == K_TASK_DIR
        || e.kind == K_NS_DIR
        || e.kind == K_FD_DIR
        || e.kind == K_FDINFO_DIR
        || e.kind == K_NET_DIR
        || e.kind == K_SYS_DIR
        || e.kind == K_SYS_KERNEL_DIR
        || e.kind == K_SYS_KERNEL_RANDOM_DIR
        || e.kind == K_SYS_VM_DIR
        || e.kind == K_SYS_FS_DIR
        || e.kind == K_SYS_NET_DIR
        || e.kind == K_SYS_FS_INOTIFY_DIR
        || e.kind == K_SYS_NET_CORE_DIR
        || e.kind == K_SYS_NET_IPV4_DIR
        || e.kind == K_SYS_NET_IPV6_DIR
        || e.kind == K_SYS_NET_IPV6_CONF_DIR
        || e.kind == K_SYS_NET_IPV6_ALL_DIR
        || e.kind == K_SYS_FS_MQUEUE_DIR
}

pub fn is_link(e: Entry) -> bool {
    matches!(
        e.kind,
        K_FD_LINK | K_EXE_LINK | K_CWD_LINK | K_ROOT_LINK | K_NS_LINK
    )
}

fn is_regular(e: Entry) -> bool {
    !is_dir(e) && !is_link(e)
}

/// True for the proc attributes `procfs::write` implements.  `/proc/sys`
/// leaves are writable exactly when their value is backed by live kernel
/// state: the UTS hostname/domainname here, `comm`/`oom_score_adj` per task.
/// A read-only limit remains read-only rather than accepting a write that the
/// kernel cannot enforce.
pub fn writable(e: Entry) -> bool {
    matches!(
        e.kind,
        K_COMM
            | K_OOM_SCORE_ADJ
            | K_SYS_KERNEL_HOSTNAME
            | K_SYS_KERNEL_DOMAINNAME
            | K_SYS_KERNEL_RANDOMIZE_VA_SPACE
    )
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
        // Truncation is deliberate: the caller's fixed line buffer bounds
        // every synthetic line.  Returning Ok keeps formatting allocation-free.
        Ok(())
    }
}

/// Append-only view of a logical proc stream starting at `start`.  `out` is a
/// fixed caller buffer; bytes before `start` are counted but not copied.  The
/// stream position is tracked across truncated writes so a short read leaves
/// the caller's file offset coherent.
pub struct Sink<'a> {
    out: &'a mut [u8],
    len: usize,
    pos: u64,
    start: u64,
}

impl<'a> Sink<'a> {
    pub fn new(out: &'a mut [u8], start: u64) -> Self {
        Sink {
            out,
            len: 0,
            pos: 0,
            start,
        }
    }

    pub fn put(&mut self, data: &[u8]) {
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

    pub fn line(&mut self, args: fmt::Arguments) {
        let mut buf = [0u8; 512];
        let mut w = LineBuf {
            buf: &mut buf,
            len: 0,
        };
        let _ = fmt::write(&mut w, args);
        let n = w.len;
        self.put(&buf[..n]);
    }

    pub fn written(&self) -> usize {
        self.len
    }

    pub fn end(&self) -> u64 {
        self.pos
    }

    pub fn is_full(&self) -> bool {
        self.len >= self.out.len()
    }
}

fn format_into(out: &mut [u8], args: fmt::Arguments) -> usize {
    let mut w = LineBuf { buf: out, len: 0 };
    let _ = fmt::write(&mut w, args);
    w.len
}

// ---------------------------------------------------------------------------
// Task helpers
// ---------------------------------------------------------------------------

unsafe fn task_ptr(pid: u32) -> *mut sched::Task {
    if pid == 0 {
        return core::ptr::null_mut();
    }
    if pid == sched::current_tgid() {
        let t = sched::current();
        if !t.is_null() && (*t).used != 0 {
            return t;
        }
    }
    sched::task_mut(pid).unwrap_or(core::ptr::null_mut())
}

unsafe fn copy_task_name(t: *mut sched::Task, out: &mut [u8]) -> usize {
    let mut n = 0;
    while n < 32 && n < out.len() {
        let b = (*t).name[n];
        if b == 0 {
            break;
        }
        out[n] = b;
        n += 1;
    }
    n
}

/// Executable basename for the current Linux process; the recorded `execve`
/// path is the only per-process command name this kernel keeps.
unsafe fn process_name(t: *mut sched::Task, pid: u32, out: &mut [u8; 64]) -> usize {
    // Linux `comm` is the task name, set at exec/fork and by PR_SET_NAME; the
    // executable path is only the fallback for a task that never got one.
    let n = copy_task_name(t, out);
    if n != 0 {
        return n;
    }
    if pid == sched::current_tgid() || pid == sched::current_tid() {
        let exe = crate::linux::proc_exe_path();
        if !exe.is_empty() {
            let start = exe
                .iter()
                .rposition(|&b| b == b'/')
                .map(|i| i + 1)
                .unwrap_or(0);
            let name = &exe[start..];
            let n = name.len().min(out.len());
            out[..n].copy_from_slice(&name[..n]);
            return n;
        }
    }
    0
}

unsafe fn thread_count(t: *mut sched::Task) -> u32 {
    let tgid = (*t).tgid;
    let mut n = 0u32;
    for i in 0..sched::MAX_TASKS as u32 {
        if let Some(p) = sched::task_mut(i) {
            if (*p).used != 0 && (*p).tgid == tgid {
                n += 1;
            }
        }
    }
    n
}

fn state_char(state: u8) -> char {
    match state {
        sched::TASK_READY | sched::TASK_RUNNING => 'R',
        sched::TASK_BLOCKED => 'D',
        sched::TASK_SLEEPING => 'S',
        sched::TASK_ZOMBIE => 'Z',
        sched::TASK_STOPPED => 'T',
        sched::TASK_UNUSED => 'X',
        _ => '?',
    }
}

fn state_desc(state: u8) -> &'static str {
    match state {
        sched::TASK_READY => "ready",
        sched::TASK_RUNNING => "running",
        sched::TASK_BLOCKED => "blocked",
        sched::TASK_SLEEPING => "sleeping",
        sched::TASK_ZOMBIE => "zombie",
        sched::TASK_STOPPED => "stopped",
        _ => "dead",
    }
}

/// Count present USER leaf pages in a Linux task's page tables.  Supervisor
/// identity/kernel/MMIO mappings never carry the USER bit and are skipped, so
/// this is a real resident-user-page count, not process size.
pub(crate) unsafe fn count_user_pages(pml4: u64) -> u64 {
    if pml4 == 0 {
        return 0;
    }
    let mask = 0x000F_FFFF_FFFF_F000u64;
    let p4 = &*(crate::vmm::phys_to_virt(pml4) as *const crate::vmm::PageTable);
    let mut pages = 0u64;
    for i4 in 0..256usize {
        let e4 = p4.entries[i4];
        if e4 & (crate::vmm::PRESENT | crate::vmm::USER)
            != (crate::vmm::PRESENT | crate::vmm::USER)
            || e4 & crate::vmm::HUGE != 0
        {
            continue;
        }
        let pp = &*(crate::vmm::phys_to_virt(e4 & mask) as *const crate::vmm::PageTable);
        for &e3 in pp.entries.iter() {
            if e3 & (crate::vmm::PRESENT | crate::vmm::USER)
                != (crate::vmm::PRESENT | crate::vmm::USER)
            {
                continue;
            }
            if e3 & crate::vmm::HUGE != 0 {
                pages += (1u64 << 30) / PAGE;
                continue;
            }
            let pd = &*(crate::vmm::phys_to_virt(e3 & mask)
                as *const crate::vmm::PageTable);
            for &e2 in pd.entries.iter() {
                if e2 & (crate::vmm::PRESENT | crate::vmm::USER)
                    != (crate::vmm::PRESENT | crate::vmm::USER)
                {
                    continue;
                }
                if e2 & crate::vmm::HUGE != 0 {
                    pages += (1u64 << 21) / PAGE;
                    continue;
                }
                let pt = &*(crate::vmm::phys_to_virt(e2 & mask)
                    as *const crate::vmm::PageTable);
                for &e1 in pt.entries.iter() {
                    if e1 & (crate::vmm::PRESENT | crate::vmm::USER)
                        == (crate::vmm::PRESENT | crate::vmm::USER)
                    {
                        pages += 1;
                    }
                }
            }
        }
    }
    pages
}

/// Resident user pages whose virtual address lies in `[start, end)`.  `/proc`
/// `smaps` needs a per-VMA figure, and a page-table walk is the only source
/// that reflects the live mappings (there is no rmap or LRU counter).
pub(crate) unsafe fn count_user_pages_range(pml4: u64, start: u64, end: u64) -> u64 {
    if pml4 == 0 || end <= start {
        return 0;
    }
    let mask = 0x000F_FFFF_FFFF_F000u64;
    let p4 = &*(crate::vmm::phys_to_virt(pml4) as *const crate::vmm::PageTable);
    let mut pages = 0u64;
    for i4 in 0..256usize {
        let base4 = (i4 as u64) << 39;
        if base4 >= end || base4 + (1u64 << 39) <= start {
            continue;
        }
        let e4 = p4.entries[i4];
        if e4 & (crate::vmm::PRESENT | crate::vmm::USER)
            != (crate::vmm::PRESENT | crate::vmm::USER)
            || e4 & crate::vmm::HUGE != 0
        {
            continue;
        }
        let pp = &*(crate::vmm::phys_to_virt(e4 & mask) as *const crate::vmm::PageTable);
        for (i3, &e3) in pp.entries.iter().enumerate() {
            let base3 = base4 + ((i3 as u64) << 30);
            if base3 >= end || base3 + (1u64 << 30) <= start {
                continue;
            }
            if e3 & (crate::vmm::PRESENT | crate::vmm::USER)
                != (crate::vmm::PRESENT | crate::vmm::USER)
            {
                continue;
            }
            if e3 & crate::vmm::HUGE != 0 {
                let lo = start.max(base3);
                let hi = end.min(base3 + (1u64 << 30));
                pages += hi.saturating_sub(lo).div_ceil(PAGE);
                continue;
            }
            let pd = &*(crate::vmm::phys_to_virt(e3 & mask)
                as *const crate::vmm::PageTable);
            for (i2, &e2) in pd.entries.iter().enumerate() {
                let base2 = base3 + ((i2 as u64) << 21);
                if base2 >= end || base2 + (1u64 << 21) <= start {
                    continue;
                }
                if e2 & (crate::vmm::PRESENT | crate::vmm::USER)
                    != (crate::vmm::PRESENT | crate::vmm::USER)
                {
                    continue;
                }
                if e2 & crate::vmm::HUGE != 0 {
                    let lo = start.max(base2);
                    let hi = end.min(base2 + (1u64 << 21));
                    pages += hi.saturating_sub(lo).div_ceil(PAGE);
                    continue;
                }
                let pt = &*(crate::vmm::phys_to_virt(e2 & mask)
                    as *const crate::vmm::PageTable);
                for (i1, &e1) in pt.entries.iter().enumerate() {
                    let va = base2 + ((i1 as u64) << 12);
                    if va < start || va >= end {
                        continue;
                    }
                    if e1 & (crate::vmm::PRESENT | crate::vmm::USER)
                        == (crate::vmm::PRESENT | crate::vmm::USER)
                    {
                        pages += 1;
                    }
                }
            }
        }
    }
    pages
}

/// Page-table pages charged to an address space (`VmPTE`).  Counts the PML4
/// itself plus every present lower-level table that is not a huge mapping.
pub(crate) unsafe fn count_page_table_pages(pml4: u64) -> u64 {
    if pml4 == 0 {
        return 0;
    }
    let mask = 0x000F_FFFF_FFFF_F000u64;
    let mut pages = 1u64; // PML4
    let p4 = &*(crate::vmm::phys_to_virt(pml4) as *const crate::vmm::PageTable);
    for i4 in 0..256usize {
        let e4 = p4.entries[i4];
        if e4 & (crate::vmm::PRESENT | crate::vmm::USER)
            != (crate::vmm::PRESENT | crate::vmm::USER)
            || e4 & crate::vmm::HUGE != 0
        {
            continue;
        }
        pages += 1;
        let pp = &*(crate::vmm::phys_to_virt(e4 & mask) as *const crate::vmm::PageTable);
        for &e3 in pp.entries.iter() {
            if e3 & (crate::vmm::PRESENT | crate::vmm::USER)
                != (crate::vmm::PRESENT | crate::vmm::USER)
            {
                continue;
            }
            if e3 & crate::vmm::HUGE != 0 {
                continue;
            }
            pages += 1;
            let pd = &*(crate::vmm::phys_to_virt(e3 & mask)
                as *const crate::vmm::PageTable);
            for &e2 in pd.entries.iter() {
                if e2 & (crate::vmm::PRESENT | crate::vmm::USER)
                    != (crate::vmm::PRESENT | crate::vmm::USER)
                {
                    continue;
                }
                if e2 & crate::vmm::HUGE != 0 {
                    continue;
                }
                pages += 1;
            }
        }
    }
    pages
}

unsafe fn vma_bytes(pml4: u64) -> u64 {
    crate::linux::proc_vm_size(pml4)
}

// ---------------------------------------------------------------------------
// fd helpers
// ---------------------------------------------------------------------------

/// Descriptor table of the task that owns `pid`, or the caller for the
/// current tgid/tid.  `sched::peek_fdtable` is the lock-free accessor used by
/// the existing /proc fd link path.
unsafe fn task_fd_table(pid: u32) -> *mut fdtable::FdTable {
    let t = if pid == sched::current_tid() || pid == sched::current_tgid() {
        sched::current()
    } else {
        task_ptr(pid)
    };
    if t.is_null() {
        core::ptr::null_mut()
    } else {
        sched::peek_fdtable(t)
    }
}

/// Rebuild the canonical synthetic path behind an opened proc entry.  Linux's
/// `readlink(/proc/self/fd/N)` names the opened object, not the procfs root;
/// the old FD_PROCFS branch returned the constant `/proc` for every proc file.
/// Only implemented classes are named; an unknown class falls back to the
/// directory that really contains it rather than inventing a leaf.
fn proc_entry_path(e: Entry, out: &mut [u8]) -> usize {
    let mut tail = [0u8; 96];
    let n = match e.kind {
        K_PID_DIR => 0,
        K_STATUS => copy_path(&mut tail, b"status"),
        K_STAT => copy_path(&mut tail, b"stat"),
        K_STATM => copy_path(&mut tail, b"statm"),
        K_CMDLINE => copy_path(&mut tail, b"cmdline"),
        K_ENVIRON => copy_path(&mut tail, b"environ"),
        K_COMM => copy_path(&mut tail, b"comm"),
        K_IO => copy_path(&mut tail, b"io"),
        K_WCHAN => copy_path(&mut tail, b"wchan"),
        K_MAPS => copy_path(&mut tail, b"maps"),
        K_SMAPS => copy_path(&mut tail, b"smaps"),
        K_SMAPS_ROLLUP => copy_path(&mut tail, b"smaps_rollup"),
        K_LIMITS => copy_path(&mut tail, b"limits"),
        K_CGROUP => copy_path(&mut tail, b"cgroup"),
        K_CHILDREN => copy_path(&mut tail, b"children"),
        K_SCHED => copy_path(&mut tail, b"sched"),
        K_SCHEDSTAT => copy_path(&mut tail, b"schedstat"),
        K_CPUSET => copy_path(&mut tail, b"cpuset"),
        K_STACK => copy_path(&mut tail, b"stack"),
        K_AUXV => copy_path(&mut tail, b"auxv"),
        K_PERSONALITY => copy_path(&mut tail, b"personality"),
        K_OOM_SCORE_ADJ => copy_path(&mut tail, b"oom_score_adj"),
        K_MOUNTS => copy_path(&mut tail, b"mounts"),
        K_MOUNTINFO => copy_path(&mut tail, b"mountinfo"),
        K_FD_DIR => copy_path(&mut tail, b"fd"),
        K_FDINFO_DIR => copy_path(&mut tail, b"fdinfo"),
        K_NS_DIR => copy_path(&mut tail, b"ns"),
        K_TASK_DIR => copy_path(&mut tail, b"task"),
        K_FD_LINK | K_FDINFO => {
            let name = if e.kind == K_FD_LINK { "fd/" } else { "fdinfo/" };
            format_into(&mut tail, format_args!("{}{}", name, e.arg))
        }
        K_NET_DIR => copy_path(&mut tail, b"net"),
        K_NET_DEV => copy_path(&mut tail, b"net/dev"),
        K_NET_IF_INET6 => copy_path(&mut tail, b"net/if_inet6"),
        K_NET_TCP => copy_path(&mut tail, b"net/tcp"),
        K_NET_TCP6 => copy_path(&mut tail, b"net/tcp6"),
        K_NET_UDP => copy_path(&mut tail, b"net/udp"),
        K_NET_UDP6 => copy_path(&mut tail, b"net/udp6"),
        K_NET_UNIX => copy_path(&mut tail, b"net/unix"),
        K_NET_ROUTE => copy_path(&mut tail, b"net/route"),
        K_NET_ARP => copy_path(&mut tail, b"net/arp"),
        K_NET_PROTOCOLS => copy_path(&mut tail, b"net/protocols"),
        K_SOCKSTAT => copy_path(&mut tail, b"net/sockstat"),
        K_SOCKSTAT6 => copy_path(&mut tail, b"net/sockstat6"),
        K_MEMINFO => copy_path(&mut tail, b"meminfo"),
        K_CPUINFO => copy_path(&mut tail, b"cpuinfo"),
        K_VERSION => copy_path(&mut tail, b"version"),
        K_UPTIME => copy_path(&mut tail, b"uptime"),
        K_LOADAVG => copy_path(&mut tail, b"loadavg"),
        K_PROC_STAT => copy_path(&mut tail, b"stat"),
        K_FILESYSTEMS => copy_path(&mut tail, b"filesystems"),
        K_PAGECACHE => copy_path(&mut tail, b"pagecache"),
        K_DISKSTATS => copy_path(&mut tail, b"diskstats"),
        K_PARTITIONS => copy_path(&mut tail, b"partitions"),
        K_DEVICES => copy_path(&mut tail, b"devices"),
        K_MISC => copy_path(&mut tail, b"misc"),
        K_MODULES => copy_path(&mut tail, b"modules"),
        K_SWAPS => copy_path(&mut tail, b"swaps"),
        K_VMSTAT => copy_path(&mut tail, b"vmstat"),
        K_INTERRUPTS => copy_path(&mut tail, b"interrupts"),
        K_SOFTIRQS => copy_path(&mut tail, b"softirqs"),
        _ => copy_path(&mut tail, b""),
    };
    let tail = core::str::from_utf8(&tail[..n]).unwrap_or("");
    if e.pid != 0 {
        format_into(out, format_args!("/proc/{}/{}", e.pid, tail))
    } else if tail.is_empty() {
        copy_path(out, b"/proc")
    } else {
        format_into(out, format_args!("/proc/{}", tail))
    }
}

fn copy_path(out: &mut [u8], s: &[u8]) -> usize {
    let n = s.len().min(out.len());
    out[..n].copy_from_slice(&s[..n]);
    n
}

/// Target string for `/proc/<pid>/fd/N`.  The descriptor table belongs to
/// `pid`'s task (or its group leader), not necessarily the caller.
pub fn fd_link_target_for(pid: u32, fd: u32, out: &mut [u8]) -> Option<usize> {
    let table = unsafe { task_fd_table(pid) };
    if table.is_null() {
        // Before the descriptor table exists, 0..2 are the console.
        if fd <= 2 {
            let s = b"/dev/console";
            let n = s.len().min(out.len());
            out[..n].copy_from_slice(&s[..n]);
            return Some(n);
        }
        return None;
    }
    let open = unsafe { fdtable::acquire(table, fd as i32) };
    if open.is_null() {
        return None;
    }
    let kind = unsafe { (*open).kind };
    let id = unsafe { (*open).pipe };
    let node = unsafe { (*open).node };
    let n = unsafe {
        match kind {
            crate::pipe::FD_FILE => {
                let mut path = [0u8; 256];
                let plen = crate::vfs::path_string(node, &mut path);
                let s: &[u8] = if plen == 0 {
                    b"/"
                } else {
                    &path[..plen.min(path.len())]
                };
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_MEMFD => {
                let s = b"/memfd:ferrum (deleted)";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_PIPE_READ | crate::pipe::FD_PIPE_WRITE => {
                format_into(out, format_args!("pipe:[{}]", id))
            }
            crate::pipe::FD_UNIX => {
                format_into(out, format_args!("socket:[{}]", socket_inode(id as u64)))
            }
            crate::net::FD_SOCKET => {
                format_into(out, format_args!("socket:[{}]", socket_inode(id as u64)))
            }
            crate::pipe::FD_PTY_SLAVE => format_into(out, format_args!("/dev/pts/{}", id)),
            crate::pipe::FD_PTY_MASTER => {
                let s = b"/dev/ptmx";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_DEV => {
                if let Some(d) = crate::devfs::info(id) {
                    format_into(out, format_args!("/dev/{}", d.name))
                } else {
                    let s = b"/dev/unknown";
                    let n = s.len().min(out.len());
                    out[..n].copy_from_slice(&s[..n]);
                    n
                }
            }
            fdtable::FD_CONSOLE_IN | fdtable::FD_CONSOLE_OUT => {
                let s = b"/dev/console";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_PIDFD => {
                let s = b"anon_inode:[pidfd]";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_SIGNALFD => {
                let s = b"anon_inode:[signalfd]";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            crate::pipe::FD_INOTIFY => {
                let s = b"anon_inode:inotify";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
            FD_PROCFS => {
                let e = Entry {
                    // `kind` is FD_PROCFS itself; the proc class is in
                    // `pipe`.  Using the fd kind here mapped 0x20 onto
                    // K_DISKSTATS and made every proc fd link name
                    // `/proc/<pid>/diskstats`.
                    kind: id as u8,
                    pid: node,
                    arg: (*open).arg,
                };
                proc_entry_path(e, out)
            }
            _ => {
                let s = b"anon_inode:[unknown]";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
            }
        }
    };
    unsafe { fdtable::open_put(open) };
    Some(n)
}

/// `struct stat` data for a synthetic object.  Times are zero on every proc
/// file; Linux procfs is not a persistent filesystem.
pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
}

fn stable_ino(e: Entry) -> u64 {
    0x5052_4f43_0000_0000u64
        | ((e.kind as u64) << 24)
        | ((e.pid as u64) << 8)
        | (e.arg as u64 & 0xff)
}

unsafe fn owner(e: Entry) -> (u32, u32) {
    let t = task_ptr(e.pid);
    if t.is_null() {
        (0, 0)
    } else {
        ((*t).cred.uid, (*t).cred.gid)
    }
}

/// Stable synthetic inode for an open socket endpoint.  Linux reports one
/// inode in `/proc/<pid>/fdinfo/<n>`, in the `socket:[...]` readlink target
/// and in the Inode column of `/proc/net/{tcp,udp,unix}`; `lsof`, `netstat`
/// and `ss` join those three views on that number.  Using a different value in
/// any one view (this layer used the raw slot in readlink) silently breaks the
/// join, so every producer calls this one function.
pub fn socket_inode(id: u64) -> u64 {
    0x534f_434b_0000_0000u64 | (id & 0xffff)
}

unsafe fn stat_fd(pid: u32, fd: u32) -> Option<Stat> {
    let table = task_fd_table(pid);
    if table.is_null() {
        return None;
    }
    let open = fdtable::acquire(table, fd as i32);
    if open.is_null() {
        return None;
    }
    let kind = (*open).kind;
    let id = (*open).pipe;
    let node = (*open).node;
    let r = match kind {
        crate::pipe::FD_FILE => crate::vfs::stat_info(node).map(|i| Stat {
            mode: i.mode as u32,
            size: i.size,
            ino: i.id,
            uid: i.uid,
            gid: i.gid,
            nlink: i.nlink.max(1),
        }),
        crate::pipe::FD_MEMFD => Some(Stat {
            mode: 0o100755,
            size: crate::memfd::size(id),
            ino: 0x4d45_4d46_0000_0000u64 | id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        crate::pipe::FD_DEV => crate::devfs::info(id).map(|d| Stat {
            mode: d.mode,
            size: 0,
            ino: 0x2000 + id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        crate::pipe::FD_PIPE_READ | crate::pipe::FD_PIPE_WRITE => Some(Stat {
            mode: 0o010600,
            size: 0,
            ino: 0x5049_5045_0000_0000u64 | id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        crate::pipe::FD_UNIX | crate::net::FD_SOCKET => Some(Stat {
            mode: 0o140777,
            size: 0,
            ino: socket_inode(id as u64),
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        crate::pipe::FD_PTY_MASTER | crate::pipe::FD_PTY_SLAVE => Some(Stat {
            mode: 0o020620,
            size: 0,
            ino: 0x5054_5900_0000_0000u64 | id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        fdtable::FD_CONSOLE_IN | fdtable::FD_CONSOLE_OUT => Some(Stat {
            mode: 0o020666,
            size: 0,
            ino: 0x434f_4e53_0000_0000u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        // A proc/sysfs file is a regular synthetic file, not the character
        // node the generic fallback describes.  `stat(/proc/self/fd/N)` must
        // report the target's type, and `fdinfo` reads this inode.
        crate::procfs::FD_PROCFS => {
            let e = Entry { kind: id as u8, pid: node, arg: (*open).arg };
            let (uid, gid) = owner(e);
            let dir = is_dir(e);
            Some(Stat {
                mode: if dir { 0o040555 } else { file_mode(e) },
                size: 0,
                ino: stable_ino(e),
                uid,
                gid,
                nlink: if dir { 2 } else { 1 },
            })
        }
        crate::sysfs::FD_SYSFS => Some(Stat {
            mode: 0o100444,
            size: 0,
            ino: 0x5359_5346_0000_0000u64 | id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
        _ => Some(Stat {
            mode: 0o020600,
            size: 0,
            ino: 0x414e_4f4e_0000_0000u64 | id as u64,
            uid: 0,
            gid: 0,
            nlink: 1,
        }),
    };
    fdtable::open_put(open);
    r
}

pub fn stat(e: Entry, follow: bool) -> Stat {
    let (uid, gid) = unsafe { owner(e) };
    let ino = stable_ino(e);
    if is_dir(e) {
        let mode = match e.kind {
            // Linux makes the descriptor and namespace directories
            // search-only for non-owners; `fdinfo`/`task` are 0555.
            K_FD_DIR => 0o040500,
            K_NS_DIR => 0o040511,
            _ => 0o040555,
        };
        return Stat {
            mode,
            size: 0,
            ino,
            uid,
            gid,
            nlink: 2,
        };
    }
    if is_link(e) {
        if follow {
            match e.kind {
                K_FD_LINK => {
                    if let Some(s) = unsafe { stat_fd(e.pid, e.arg) } {
                        return s;
                    }
                }
                K_EXE_LINK => {
                    return Stat {
                        mode: 0o100555,
                        size: 0,
                        ino,
                        uid,
                        gid,
                        nlink: 1,
                    };
                }
                K_CWD_LINK | K_ROOT_LINK => {
                    return Stat {
                        mode: 0o040555,
                        size: 0,
                        ino,
                        uid,
                        gid,
                        nlink: 2,
                    };
                }
                _ => {}
            }
        }
        return Stat {
            mode: 0o120777,
            size: 0,
            ino,
            uid,
            gid,
            nlink: 1,
        };
    }
    Stat {
        mode: file_mode(e),
        size: 0,
        ino,
        uid,
        gid,
        nlink: 1,
    }
}

/// Linux mode bits for a synthetic proc file.  The modes matter: `0666`-looking
/// proc files that are really `0400` (auxv, io, personality, stack) are where a
/// same-uid helper legitimately gets `EACCES`, and `stat`/`access` must agree
/// with `open`.
fn file_mode(e: Entry) -> u32 {
    match e.kind {
        // Owner-read-only per-task files (Linux uses 0400).
        K_ENVIRON | K_IO | K_STACK | K_AUXV | K_PERSONALITY | K_SCHEDSTAT
        | K_CPUSET => 0o100400,
        // Owner-writable text files.
        K_COMM | K_OOM_SCORE_ADJ | K_SCHED => 0o100644,
        // Read-only sysctls.  The mode must describe what this kernel will
        // actually accept: every sysctl leaf below is read-only here, so it
        // is 0444 rather than Linux's nominal 0644.  A tool that pre-checks
        // the mode is then told the truth instead of receiving EACCES from
        // `open(O_WRONLY)` on a file that looked writable.
        K_SYS_KERNEL_OSTYPE | K_SYS_KERNEL_OSRELEASE | K_SYS_KERNEL_VERSION
        | K_SYS_KERNEL_RANDOM_BOOT_ID | K_SYS_KERNEL_RANDOM_UUID
        | K_SYS_KERNEL_RANDOM_ENTROPY | K_SYS_FS_FILE_NR | K_SYS_FS_INODE_NR
        | K_SYS_KERNEL_CAP_LAST_CAP => 0o100444,
        // The two UTS names and the global ASLR switch are applied by the
        // write path, so these (and only these) sysctls claim 0644.
        K_SYS_KERNEL_HOSTNAME | K_SYS_KERNEL_DOMAINNAME
        | K_SYS_KERNEL_RANDOMIZE_VA_SPACE => 0o100644,
        _ => 0o100444,
    }
}

/// Permission check for an already-resolved proc object.  `want` uses
/// Linux's R_OK=4/W_OK=2/X_OK=1 bits.  Root bypasses the DAC check, matching
/// the capability model this kernel already uses for VFS access.  For a
/// pid-bearing object the file's owner is the target task's uid/gid; for
/// system files it is uid 0.
pub fn access(e: Entry, want: u8) -> i64 {
    if want & !7 != 0 {
        return EINVAL;
    }
    if want == 0 {
        return 0;
    }
    let (uid, gid) = unsafe { owner(e) };
    let cur = crate::cred::current();
    if cur.euid == 0 {
        if want & 1 != 0 && !is_dir(e) {
            return EACCES;
        }
        return 0;
    }
    let mode = if is_dir(e) { 0o040555 } else { file_mode(e) };
    let shift = if cur.euid == uid {
        6
    } else if cur.egid == gid
        || cur.groups[..(cur.ngroups as usize).min(cur.groups.len())].contains(&gid)
    {
        3
    } else {
        0
    };
    let allowed = ((mode >> shift) & 7) as u8;
    if want & allowed != want {
        return EACCES;
    }
    0
}

/// Task-slot generation for an already-open pid-bearing proc file.  The
/// open description records this so a slot reused by a new process reports
/// `ESRCH` instead of exposing the replacement's state.
pub fn task_generation(pid: u32) -> Option<u32> {
    if pid == 0 {
        return Some(0);
    }
    unsafe { sched::task_mut(pid).map(|t| (*t).group_gen) }
}

// ---------------------------------------------------------------------------
// Link targets
// ---------------------------------------------------------------------------

unsafe fn cwd_path(t: *mut sched::Task, out: &mut [u8]) -> usize {
    let idx = (*t).cwd;
    if idx == 0 {
        out[0] = b'/';
        return 1;
    }
    if !crate::vfs::node_used(idx)
        || crate::vfs::node_generation(idx) != Some((*t).cwd_gen)
    {
        return 0;
    }
    let n = crate::vfs::path_string(idx, out);
    if n == 0 {
        out[0] = b'/';
        1
    } else {
        n
    }
}

pub fn link_target(e: Entry, out: &mut [u8]) -> Option<usize> {
    match e.kind {
        K_FD_LINK => fd_link_target_for(e.pid, e.arg, out),
        K_NS_LINK => crate::linux::proc_ns_link_target(e.pid, e.arg as u8, out),
        K_EXE_LINK => {
            if e.pid != self_pid() && e.pid != sched::current_tid() {
                return None;
            }
            let exe = crate::linux::proc_exe_path();
            if exe.is_empty() {
                return None;
            }
            let n = exe.len().min(out.len());
            out[..n].copy_from_slice(&exe[..n]);
            Some(n)
        }
        K_ROOT_LINK => crate::linux::proc_root_path(e.pid, out),
        K_CWD_LINK => {
            let t = unsafe { task_ptr(e.pid) };
            if t.is_null() {
                return None;
            }
            let n = unsafe { cwd_path(t, out) };
            if n == 0 {
                None
            } else {
                Some(n)
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Content generators
// ---------------------------------------------------------------------------

unsafe fn emit_status(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let mut name = [0u8; 64];
    let nlen = process_name(t, e.pid, &mut name);
    let name = core::str::from_utf8(&name[..nlen]).unwrap_or("?");
    let cred = (*t).cred;
    let tgid = (*t).tgid;
    let (soft, hard, used, high) = {
        let table = sched::peek_fdtable(t);
        if table.is_null() {
            (fdtable::FD_SOFT_DEFAULT, fdtable::FD_HARD_MAX, 0, 0)
        } else {
            fdtable::limits(table)
        }
    };
    let _ = (soft, hard, used);
    let vma = vma_bytes((*t).pml4);
    let rss_pages = if (*t).state == sched::TASK_ZOMBIE {
        0
    } else {
        count_user_pages((*t).pml4)
    };
    // `max_rss_pages` is the resident high-water mark.  `getrusage` samples
    // the live page tables before reporting `ru_maxrss`, and the status file
    // must do the same: a task that has never called `getrusage` still has
    // resident memory, and reporting `VmHWM: 0` for it would be a fabricated
    // zero that also fails the invariant `VmHWM >= VmRSS`.
    if rss_pages > (*t).max_rss_pages {
        (*t).max_rss_pages = rss_pages;
    }
    out.line(format_args!("Name:\t{}\n", name));
    out.line(format_args!("Umask:\t{:04o}\n", cred.umask));
    out.line(format_args!(
        "State:\t{} ({})\n",
        state_char((*t).state),
        state_desc((*t).state)
    ));
    out.line(format_args!("Tgid:\t{}\n", tgid));
    out.line(format_args!("Ngid:\t0\n"));
    out.line(format_args!("Pid:\t{}\n", (*t).tid));
    out.line(format_args!("PPid:\t{}\n", (*t).parent));
    out.line(format_args!("TracerPid:\t0\n"));
    out.line(format_args!(
        "Uid:\t{} {} {} {}\n",
        cred.uid, cred.euid, cred.suid, cred.fsuid
    ));
    out.line(format_args!(
        "Gid:\t{} {} {} {}\n",
        cred.gid, cred.egid, cred.sgid, cred.fsgid
    ));
    // Linux's `FDSize` is the capacity of the live descriptor table, not the
    // hard system limit.  This kernel allocates fd slots in 64-entry chunks,
    // so the honest capacity is `high_water` rounded up to the next chunk; a
    // task whose table is gone (a zombie, or one that never opened a file)
    // reports 0 exactly as Linux does after `exit_files()`.
    let table = sched::peek_fdtable(t);
    let fdsize = if table.is_null() || high == 0 {
        0
    } else {
        (high + 63) & !63
    };
    out.line(format_args!("FDSize:\t{}\n", fdsize));
    out.line(format_args!("Groups:\t"));
    let ngroups = (cred.ngroups as usize).min(cred.groups.len());
    for i in 0..ngroups {
        out.line(format_args!("{} ", cred.groups[i]));
    }
    out.line(format_args!("\n"));
    // Linux-compatible capability/secure-exec projection.  The native
    // Authority handles are deliberately not exposed here: this is the
    // numeric Linux ABI view only.
    let (capsets, _securebits) = unsafe { crate::linux::caps_snapshot(t) };
    out.line(format_args!("CapInh:\t{:016x}\n", capsets.inheritable));
    out.line(format_args!("CapPrm:\t{:016x}\n", capsets.permitted));
    out.line(format_args!("CapEff:\t{:016x}\n", capsets.effective));
    out.line(format_args!("CapBnd:\t{:016x}\n", capsets.bounding));
    out.line(format_args!("CapAmb:\t{:016x}\n", capsets.ambient));
    out.line(format_args!("NoNewPrivs:\t{}\n", (*t).nnp));
    out.line(format_args!("Seccomp:\t{}\n", (*t).seccomp));
    // Linux prints the effective BPF filter count next to the mode.  Read it
    // from the task's real filter chain: strict mode installs none, and a
    // task that stacked several filters reports how many are live rather
    // than a hardcoded one.
    let filters = if (*t).seccomp == 2 {
        unsafe { crate::linux::seccomp_filter_count((*t).seccomp_filter) }
    } else {
        0
    };
    out.line(format_args!("Seccomp_filters:\t{}\n", filters));
    let (pending, blocked, ignored, caught) = crate::linux::proc_sig_masks(e.pid);
    let sig_max = {
        let table = sched::peek_fdtable(t);
        crate::linux::get_limit(crate::linux::RLIMIT_SIGPENDING, table)
            .map(|(soft, _)| soft)
            .unwrap_or(0)
    };
    out.line(format_args!(
        "SigQ:\t{}/{}\n",
        pending.count_ones(),
        sig_max
    ));
    out.line(format_args!("SigPnd:\t{:016x}\n", pending));
    out.line(format_args!("ShdPnd:\t{:016x}\n", pending));
    out.line(format_args!("SigBlk:\t{:016x}\n", blocked));
    out.line(format_args!("SigIgn:\t{:016x}\n", ignored));
    out.line(format_args!("SigCgt:\t{:016x}\n", caught));
    let cpu_mask = if (*t).pinned_cpu >= 0 {
        1u64 << (*t).pinned_cpu as u32
    } else {
        let n = crate::smp::online_count().max(1).min(64);
        if n == 64 { u64::MAX } else { (1u64 << n) - 1 }
    };
    out.line(format_args!("Cpus_allowed:\t{:x}\n", cpu_mask));
    if cpu_mask.count_ones() == 1 {
        out.line(format_args!(
            "Cpus_allowed_list:\t{}\n",
            cpu_mask.trailing_zeros()
        ));
    } else {
        out.line(format_args!(
            "Cpus_allowed_list:\t0-{}\n",
            crate::smp::online_count().max(1).saturating_sub(1)
        ));
    }
    out.line(format_args!("Mems_allowed:\t1\n"));
    out.line(format_args!("Mems_allowed_list:\t0\n"));
    out.line(format_args!("voluntary_ctxt_switches:\t{}\n", (*t).nvcsw));
    out.line(format_args!(
        "nonvoluntary_ctxt_switches:\t{}\n",
        (*t).nivcsw
    ));
    // Linux prints one ID per PID namespace, outermost first, for each of the
    // four id fields (`NStgid`, `NSpid`, `NSpgid`, `NSsid`).  This kernel has
    // at most one nesting level, so a task in a namespace prints
    // `<local>\t<initial>` and a task in the initial namespace prints one
    // column.  A field the kernel does not maintain prints 0 rather than a
    // made-up ID.
    let (local_tid, raw_tid) = crate::linux::ns_local_and_raw_tid(e.pid);
    let (local_pid, local_pgid, local_sid) =
        unsafe { crate::linux::ns_local_pid_ids(e.pid) };
    let raw_pgid = (*t).pgid;
    let raw_sid = (*t).session;
    if local_tid == raw_tid {
        out.line(format_args!("NStgid:\t{}\n", raw_tid));
        out.line(format_args!("NSpid:\t{}\n", raw_tid));
    } else {
        out.line(format_args!("NStgid:\t{}\t{}\n", local_pid, raw_tid));
        out.line(format_args!("NSpid:\t{}\t{}\n", local_tid, raw_tid));
    }
    if raw_pgid != 0 {
        if local_pgid == raw_pgid {
            out.line(format_args!("NSpgid:\t{}\n", raw_pgid));
        } else {
            out.line(format_args!("NSpgid:\t{}\t{}\n", local_pgid, raw_pgid));
        }
    } else {
        out.line(format_args!("NSpgid:\t0\n"));
    }
    if raw_sid != 0 {
        if local_sid == raw_sid {
            out.line(format_args!("NSsid:\t{}\n", raw_sid));
        } else {
            out.line(format_args!("NSsid:\t{}\t{}\n", local_sid, raw_sid));
        }
    } else {
        out.line(format_args!("NSsid:\t0\n"));
    }
    out.line(format_args!("Threads:\t{}\n", thread_count(t)));
    if vma > (*t).vm_peak_bytes {
        (*t).vm_peak_bytes = vma;
    }
    let (text_start, text_end, data_start, data_end, stack_start, stack_end) =
        crate::linux::proc_vma_ranges((*t).pml4);
    let (rss_anon, rss_file, rss_shmem) =
        crate::linux::proc_rss_breakdown((*t).pml4, (*t).abi == 1 && (*t).mm_held != 0);
    let pte_pages = if (*t).abi == 1 && (*t).mm_held != 0 {
        unsafe { count_page_table_pages((*t).pml4) }
    } else {
        0
    };
    out.line(format_args!("VmSize:\t{} kB\n", vma / 1024));
    out.line(format_args!("VmPeak:\t{} kB\n", (*t).vm_peak_bytes / 1024));
    out.line(format_args!("VmLck:\t0 kB\n"));
    out.line(format_args!("VmPin:\t0 kB\n"));
    out.line(format_args!("VmHWM:\t{} kB\n", (*t).max_rss_pages * (PAGE / 1024)));
    out.line(format_args!("VmRSS:\t{} kB\n", rss_pages * (PAGE / 1024)));
    out.line(format_args!(
        "RssAnon:\t{} kB\n",
        rss_anon * (PAGE / 1024)
    ));
    out.line(format_args!(
        "RssFile:\t{} kB\n",
        rss_file * (PAGE / 1024)
    ));
    out.line(format_args!(
        "RssShmem:\t{} kB\n",
        rss_shmem * (PAGE / 1024)
    ));
    out.line(format_args!("VmData:\t{} kB\n", data_end.saturating_sub(data_start) / 1024));
    out.line(format_args!("VmStk:\t{} kB\n", stack_end.saturating_sub(stack_start) / 1024));
    out.line(format_args!("VmExe:\t{} kB\n", text_end.saturating_sub(text_start) / 1024));
    out.line(format_args!("VmLib:\t{} kB\n", crate::linux::proc_vma_lib_bytes((*t).pml4) / 1024));
    out.line(format_args!("VmPTE:\t{} kB\n", pte_pages * (PAGE / 1024)));
    let swap_kb = if (*t).abi == 1 && (*t).mm_held != 0 {
        crate::swap::count_swap_space((*t).pml4) * (PAGE / 1024)
    } else {
        0
    };
    out.line(format_args!("VmSwap:\t{} kB\n", swap_kb));
    // Fields modern libc/psutil read and expect to exist.  There is no hugetlb
    // pool and no THP, so the values are the real zero/disabled state;
    // `untag_mask` is the x86_64 default linear-address tag mask, which
    // `prctl(PR_SET_TAGGED_ADDR_CTRL)` reports unchanged.
    out.line(format_args!("HugetlbPages:\t0 kB\n"));
    out.line(format_args!("CoreDumping:\t0\n"));
    out.line(format_args!("THP_enabled:\t0\n"));
    out.line(format_args!("untag_mask:\t0xffffffffffffffff\n"));
    Ok(())
}

unsafe fn emit_stat(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let mut name = [0u8; 64];
    let nlen = process_name(t, e.pid, &mut name);
    for b in name[..nlen].iter_mut() {
        if *b == b'(' || *b == b')' || *b == b'\n' {
            *b = b'_';
        }
    }
    let name = core::str::from_utf8(&name[..nlen]).unwrap_or("?");
    let vma = vma_bytes((*t).pml4);
    let rss_pages = if (*t).state == sched::TASK_ZOMBIE {
        0
    } else {
        count_user_pages((*t).pml4)
    };
    let utime = (*t).user_ticks / 10;
    let stime = (*t).sys_ticks / 10;
    let cutime = (*t).child_utime / 10;
    let cstime = (*t).child_stime / 10;
    let (pending, blocked, ignored, caught) = crate::linux::proc_sig_masks(e.pid);
    let (text_start, text_end, data_start, data_end, stack_start, _stack_end) =
        crate::linux::proc_vma_ranges((*t).pml4);
    let starttime = (*t).start_ms / 10;
    let processor = if (*t).on_cpu >= 0 {
        (*t).on_cpu as u64
    } else if (*t).pinned_cpu >= 0 {
        (*t).pinned_cpu as u64
    } else {
        0
    };
    let exit_code = if (*t).state == sched::TASK_ZOMBIE {
        (*t).exit_code
    } else {
        0
    };
    let rsslim = crate::linux::get_limit(crate::linux::RLIMIT_RSS, sched::peek_fdtable(t))
        .map(|(soft, _)| soft)
        .unwrap_or(u64::MAX);
    let policy = crate::linux::proc_sched_policy((*t).tid);
    // Linux prints exactly 52 space-separated fields.  The old formatter
    // stopped at field 38 and shifted `rt_priority`/`policy` onto
    // `start_data`/`start_brk`, so a positional parser read the wrong values
    // for every field from 40 onwards.  Field numbers follow proc(5):
    //
    //   1 pid  2 comm  3 state  4 ppid  5 pgrp  6 session  7 tty_nr
    //   8 tpgid  9 flags  10 minflt  11 cminflt  12 majflt  13 cmajflt
    //   14 utime  15 stime  16 cutime  17 cstime  18 priority  19 nice
    //   20 num_threads  21 itrealvalue  22 starttime  23 vsize  24 rss
    //   25 rsslim  26 startcode  27 endcode  28 startstack  29 kstkesp
    //   30 kstkeip  31 signal  32 blocked  33 sigignore  34 sigcatch
    //   35 wchan  36 nswap  37 cnswap  38 exit_signal  39 processor
    //   40 rt_priority  41 policy  42 delayacct_blkio_ticks  43 guest_time
    //   44 cguest_time  45 start_data  46 end_data  47 start_brk
    //   48 arg_start  49 arg_end  50 env_start  51 env_end  52 exit_code
    //
    // There is no RT scheduling class (rt_priority is 0), no delay
    // accounting (42 is 0), no guest time and no saved `arg_start`/`env_start`
    // addresses in the task record; those fields are 0 rather than a pointer
    // that could name the wrong range.  `signal` is the real pending mask.
    // Fields 7/8: `tty_nr` is the controlling terminal's device number in
    // `new_encode_dev` packing and `tpgid` is the foreground process group on
    // it (-1 when there is none, exactly like Linux).  The PTY layer owns
    // both facts; `/dev/pts/N` is major 136, minor N, so a task whose session
    // has a controlling terminal reports that device.  A session with no
    // terminal keeps `0 -1`, which is the real "no tty" answer, not a
    // placeholder.
    let (tty_nr, tpgid) = {
        let sid = (*t).session;
        match crate::pty::session_ctty(sid) {
            Some((pty_id, fg_pgrp)) => {
                let dev = crate::mount::dev_encode(136, pty_id as u32);
                (dev as i64, if fg_pgrp == 0 { -1i64 } else { fg_pgrp as i64 })
            }
            None => (0i64, -1i64),
        }
    };
    // Fields 10..13: the fault counters.  Linux splits them into the task's
    // own (`minflt`/`majflt`) and its reaped children's (`cminflt`/
    // `cmajflt`); this kernel keeps both sets, so all four are live.  Fields
    // 48..51 (`arg_start`/`env_start`) stay 0 because this kernel does not
    // retain the initial-vector addresses.  The format string is the proc(5)
    // 52-field layout, positionally verified by `procstat_fields`.
    out.line(format_args!(
        "{} ({}) {} {} {} {} {} {} 0 {} {} {} {} {} {} {} {} {} {} {} 0 {} {} {} {} {} {} {} 0 0 {} {} {} {} 0 0 0 {} {} 0 {} 0 0 0 {} {} {} 0 0 0 0 {}\n",
        (*t).tid,               //  1 pid
        name,                   //  2 comm
        state_char((*t).state), //  3 state
        (*t).parent,            //  4 ppid
        (*t).pgid,              //  5 pgrp
        (*t).session,           //  6 session
        tty_nr,                 //  7 tty_nr
        tpgid,                  //  8 tpgid
        (*t).min_flt,           // 10 minflt
        (*t).child_min_flt,     // 11 cminflt
        (*t).maj_flt,           // 12 majflt
        (*t).child_maj_flt,     // 13 cmajflt
        utime,                  // 14 utime
        stime,                  // 15 stime
        cutime,                 // 16 cutime
        cstime,                 // 17 cstime
        (*t).nice + 20,         // 18 priority
        (*t).nice,              // 19 nice
        thread_count(t),        // 20 num_threads
        starttime,              // 22 starttime
        vma,                    // 23 vsize
        rss_pages,              // 24 rss
        rsslim,                 // 25 rsslim
        text_start,             // 26 startcode
        text_end,               // 27 endcode
        stack_start,            // 28 startstack
        pending,                // 31 signal
        blocked,                // 32 blocked
        ignored,                // 33 sigignore
        caught,                 // 34 sigcatch
        SIGCHLD,                // 38 exit_signal
        processor,              // 39 processor
        policy,                 // 41 policy
        data_start,             // 45 start_data
        data_end,               // 46 end_data
        (*t).brk_start,         // 47 start_brk
        exit_code,              // 52 exit_code
    ));
    Ok(())
}

unsafe fn emit_statm(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let vma = vma_bytes((*t).pml4);
    let linux_mm = (*t).abi == 1 && (*t).mm_held != 0;
    let rss = if (*t).state == sched::TASK_ZOMBIE {
        0
    } else {
        count_user_pages((*t).pml4)
    };
    let (text_start, text_end, data_start, data_end, _stack_start, _) =
        crate::linux::proc_vma_ranges((*t).pml4);
    // Linux `task_statm()`: shared = file + shmem resident pages; text is the
    // executable span; data is the data segment; lib and dt are always 0 in
    // Linux.  The old five zeros contradicted `/proc/<pid>/status` whenever
    // RssFile was nonzero.  `data` is the data VMA span, not the distance to
    // the initial stack: the latter produced a ~34-billion-page value for a
    // normal 64-bit process and did not agree with `VmData`.
    let (_anon, file, shmem) = crate::linux::proc_rss_breakdown((*t).pml4, linux_mm);
    let shared = if linux_mm { file.saturating_add(shmem) } else { 0 };
    let text = text_end.saturating_sub(text_start).div_ceil(PAGE);
    let data = data_end.saturating_sub(data_start).div_ceil(PAGE);
    let size_pages = vma.div_ceil(PAGE);
    out.line(format_args!(
        "{} {} {} {} 0 {} 0\n",
        size_pages, rss, shared, text, data
    ));
    Ok(())
}

/// `/proc/<pid>/io`.
///
/// Linux distinguishes bytes that actually reached storage (`read_bytes` /
/// `write_bytes`) from the logical amounts (`rchar` / `wchar`).  This kernel's
/// page cache sits above the same read/write entry points, so a cache hit and
/// a miss are indistinguishable at the syscall boundary.  Reporting the same
/// figure for both pairs is honest about that; inventing a separate
/// cache-miss count would not be.  `cancelled_write_bytes` is genuinely zero
/// because no write is ever cancelled after being accepted.
unsafe fn emit_io(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    out.line(format_args!("rchar: {}\n", (*t).rchar));
    out.line(format_args!("wchar: {}\n", (*t).wchar));
    out.line(format_args!("syscr: {}\n", (*t).syscr));
    out.line(format_args!("syscw: {}\n", (*t).syscw));
    out.line(format_args!("read_bytes: {}\n", (*t).rchar));
    out.line(format_args!("write_bytes: {}\n", (*t).wchar));
    out.line(format_args!("cancelled_write_bytes: 0\n"));
    Ok(())
}

/// `/proc/<pid>/smaps_rollup`: delegate to the VMA-aware implementation in
/// `linux.rs`, which already owns the per-address-space mapping table.
unsafe fn emit_smaps_rollup(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    // A kernel/internal task has no Linux mapping table; an empty rollup is
    // honest (it has no user mappings), not a fabricated one.
    let linux_mm = (*t).abi == 1 && (*t).mm_held != 0;
    crate::linux::proc_smaps_rollup((*t).pml4, linux_mm, out);
    Ok(())
}

/// `/proc/<pid>/wchan`.
///
/// On Linux this is the kernel symbol the task is sleeping in.  This kernel
/// keeps no per-task saved instruction pointer and exports no symbol table to
/// user space, so a symbol name would be invented.  What it *does* know is the
/// scheduler's wait classification, so the file reports that instead:
///
///   `0`        -- not blocked (Linux also prints 0 for a running task)
///   `input`    -- blocked in `wait_input` (the keyboard/console path)
///   `blocked`  -- TASK_BLOCKED with no more specific class, e.g. a futex,
///                 pipe or poll wait
///   `sleeping` -- a timed `sleep_ms`
///   `stopped`, `zombie`, `running`, `ready` for the non-waiting states
///
/// That is less informative than Linux and it is not pretending otherwise:
/// a tool that greps for a symbol sees a word it can still group by, and the
/// code says exactly why the word is not a symbol.
unsafe fn emit_wchan(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let name = match (*t).state {
        sched::TASK_BLOCKED => match (*t).wait_kind {
            sched::WAIT_INPUT => "input",
            _ => "blocked",
        },
        sched::TASK_SLEEPING => "sleeping",
        sched::TASK_STOPPED => "stopped",
        sched::TASK_ZOMBIE => "zombie",
        sched::TASK_RUNNING => "running",
        sched::TASK_READY => "ready",
        _ => "0",
    };
    out.line(format_args!("{}\n", name));
    Ok(())
}

/// `/proc/<pid>/children`: the live children of this task, space separated.
///
/// The scheduler records each child's parent slot and the parent's group
/// generation, so a recycled slot cannot make a new process inherit another
/// process's children.  Linux prints a trailing space before the newline.
unsafe fn emit_children(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let gen = (*t).group_gen;
    for i in 0..sched::MAX_TASKS as u32 {
        let Some(c) = sched::task_mut(i) else { continue };
        if (*c).used == 0 || (*c).parent != e.pid || (*c).parent_gen != gen {
            continue;
        }
        out.line(format_args!("{} ", (*c).tid));
    }
    out.put(b"\n");
    Ok(())
}

/// `/proc/<pid>/sched`: the scheduler fields this kernel actually maintains.
///
/// Linux's file is a CFS dump with dozens of fields.  Emitting every field
/// would mean inventing load weights and vruntime; this emits the same key
/// names for the values that exist (switch counts, executed time, policy,
/// priority) and omits the rest.  A reader that greps a key gets a real
/// number, and a reader that indexes by position is no worse off than with a
/// fabricated zero.
unsafe fn emit_sched(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let mut name = [0u8; 64];
    let nlen = process_name(t, e.pid, &mut name);
    let name = core::str::from_utf8(&name[..nlen]).unwrap_or("?");
    let policy = crate::linux::proc_sched_policy((*t).tid);
    let switches = (*t).nvcsw.saturating_add((*t).nivcsw);
    let runtime_ticks = (*t).user_ticks.saturating_add((*t).sys_ticks);
    out.line(format_args!(
        "{} ({} , #threads: {})\n",
        name,
        (*t).tid,
        thread_count(t)
    ));
    out.line(format_args!(
        "-------------------------------------------------------------------\n"
    ));
    out.line(format_args!("  .nr_switches                 : {}\n", switches));
    out.line(format_args!(
        "  .nr_voluntary_switches       : {}\n",
        (*t).nvcsw
    ));
    out.line(format_args!(
        "  .nr_involuntary_switches     : {}\n",
        (*t).nivcsw
    ));
    out.line(format_args!(
        "  .se.sum_exec_runtime         : {}.{:06}\n",
        runtime_ticks / 1000,
        (runtime_ticks % 1000) * 1000
    ));
    out.line(format_args!("  .se.nr_migrations            : 0\n"));
    out.line(format_args!("  .policy                      : {}\n", policy));
    out.line(format_args!(
        "  .prio                        : {}\n",
        (*t).nice as i32 + 120
    ));
    out.line(format_args!("  .clock-delta                 : 0\n"));
    Ok(())
}

/// `/proc/<pid>/schedstat`: Linux's three `unsigned long long` fields are
/// time spent on a CPU (ns), time spent runnable but waiting (ns), and the
/// number of timeslices.  The scheduler accounts all three at its dispatch
/// points, so this is measured state; the picture is millisecond-granular
/// because the kernel's run-time clock is the PIT/TSC millisecond base.
unsafe fn emit_schedstat(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let runtime_ms = (*t).user_ticks.saturating_add((*t).sys_ticks);
    out.line(format_args!(
        "{} {} {}\n",
        runtime_ms.saturating_mul(1_000_000),
        (*t).run_delay_ms.saturating_mul(1_000_000),
        (*t).timeslices
    ));
    Ok(())
}

/// Append a decimal number to a small byte buffer without allocating.
fn append_decimal(buf: &mut [u8], used: &mut usize, mut value: u32) {
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    if value == 0 {
        digits[0] = b'0';
        n = 1;
    } else {
        while value != 0 && n < digits.len() {
            digits[n] = b'0' + (value % 10) as u8;
            value /= 10;
            n += 1;
        }
    }
    while n > 0 && *used < buf.len() {
        n -= 1;
        buf[*used] = digits[n];
        *used += 1;
    }
}

/// Emit the online CPU set in Linux's cpulist grammar (`0-3,5`).
///
/// `/proc/<pid>/cpuset` reports the cpuset cgroup's CPU list.  This kernel has
/// no cpuset controller, so the only truthful answer is the root cpuset: every
/// online CPU.  `sched_setaffinity` restrictions remain visible in
/// `status`'s `Cpus_allowed`, exactly as on Linux with a root cpuset.
fn emit_online_cpus(out: &mut Sink) {
    let mut buf = [0u8; 128];
    let mut used = 0usize;
    let mut cpu = 0usize;
    let mut first = true;
    while cpu < crate::smp::MAX_CPUS && used + 16 < buf.len() {
        if !crate::smp::is_online(cpu) {
            cpu += 1;
            continue;
        }
        let start = cpu;
        while cpu + 1 < crate::smp::MAX_CPUS
            && crate::smp::is_online(cpu + 1)
        {
            cpu += 1;
        }
        if !first {
            buf[used] = b',';
            used += 1;
        }
        append_decimal(&mut buf, &mut used, start as u32);
        if cpu != start {
            buf[used] = b'-';
            used += 1;
            append_decimal(&mut buf, &mut used, cpu as u32);
        }
        first = false;
        cpu += 1;
    }
    buf[used] = b'\n';
    used += 1;
    out.put(&buf[..used]);
}

/// `/proc/<pid>/stack`.
///
/// This kernel has no unwinder and keeps no per-task kernel frame pointer, so
/// it cannot print a truthful symbol trace.  For the calling task the file is
/// empty, which is what Linux prints for a task whose trace is unavailable;
/// for another task it is `EPERM`, because exposing another address space's
/// kernel stack is a privileged operation this kernel cannot service.  An
/// invented `[<0>]` line would be worse than the empty file.
unsafe fn emit_stack(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    if e.pid != self_pid() && e.pid != sched::current_tid() {
        return Err(EPERM);
    }
    let _ = (t, out);
    Ok(())
}

unsafe fn emit_cmdline(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    // Report the argv the image was actually exec'd with, recorded at exec
    // time (`sched::set_exec_args`).  The entries are already NUL separated
    // with a trailing NUL, which is exactly the proc format, so the bytes are
    // streamed verbatim through the read-offset `Sink`: a caller reading 8
    // bytes at a time reassembles the same block as one read.
    //
    // A task that never exec'd (kernel thread, native task, or a slot only
    // just created) has no record and contributes nothing.  That is Linux's
    // zero-byte answer, and it is what tells `ps` to show `comm` instead of
    // inventing an argument list from the task name.
    out.put(sched::exec_args((*t).id).argv());
    Ok(())
}

/// `/proc/<pid>/environ`: the environment block the image was exec'd with, in
/// the same `NAME=value\0` form as `cmdline`.  Same zero-length rule for a
/// task with no recorded exec; there is deliberately no synthesized `PATH=`
/// or other filler.
unsafe fn emit_environ(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    out.put(sched::exec_args((*t).id).envp());
    Ok(())
}

unsafe fn emit_maps(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    // Only Linux address spaces have synthetic stack/vDSO and VMA metadata.
    // A kernel/internal task's maps file is empty rather than fabricated.
    let linux_mm = (*t).abi == 1 && (*t).mm_held != 0;
    crate::linux::proc_emit_maps((*t).pml4, linux_mm, out);
    Ok(())
}

unsafe fn emit_limits(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let table = sched::peek_fdtable(t);
    out.line(format_args!(
        "{:<25} {:<20} {:<20} {}\n",
        "Limit", "Soft Limit", "Hard Limit", "Units"
    ));
    // Linux emits the 16 resources in numeric order and tools such as
    // `ulimit`/`systemd`/psutil index them positionally.  Every row therefore
    // comes from the same `linux::get_limit` the syscall uses, so the file and
    // `getrlimit` cannot disagree, and "unlimited" is printed only when the
    // kernel really returns RLIM_INFINITY.  This table used to be a separate
    // hardcoded list that was missing `Max pending signals` and
    // `Max msgqueue size`, which shifted every later row for a positional
    // parser.
    const ROWS: [(u64, &str, &str); 16] = [
        (crate::linux::RLIMIT_CPU, "Max cpu time", "seconds"),
        (crate::linux::RLIMIT_FSIZE, "Max file size", "bytes"),
        (crate::linux::RLIMIT_DATA, "Max data size", "bytes"),
        (crate::linux::RLIMIT_STACK, "Max stack size", "bytes"),
        (crate::linux::RLIMIT_CORE, "Max core file size", "bytes"),
        (crate::linux::RLIMIT_RSS, "Max resident set", "bytes"),
        (crate::linux::RLIMIT_NPROC, "Max processes", "processes"),
        (crate::linux::RLIMIT_NOFILE, "Max open files", "files"),
        (crate::linux::RLIMIT_MEMLOCK, "Max locked memory", "bytes"),
        (crate::linux::RLIMIT_AS, "Max address space", "bytes"),
        (crate::linux::RLIMIT_LOCKS, "Max file locks", "locks"),
        (crate::linux::RLIMIT_SIGPENDING, "Max pending signals", "signals"),
        (crate::linux::RLIMIT_MSGQUEUE, "Max msgqueue size", "bytes"),
        (crate::linux::RLIMIT_NICE, "Max nice priority", ""),
        (crate::linux::RLIMIT_RTPRIO, "Max realtime priority", ""),
        (crate::linux::RLIMIT_RTTIME, "Max realtime timeout", "us"),
    ];
    for (resource, label, units) in ROWS {
        let (soft, hard) = crate::linux::get_limit(resource, table)
            .unwrap_or((crate::linux::RLIM_INFINITY, crate::linux::RLIM_INFINITY));
        if soft == crate::linux::RLIM_INFINITY {
            out.line(format_args!(
                "{:<25} {:<20} {:<20} {}\n", label, "unlimited", "unlimited", units
            ));
        } else if hard == crate::linux::RLIM_INFINITY {
            out.line(format_args!(
                "{:<25} {:<20} {:<20} {}\n", label, soft, "unlimited", units
            ));
        } else {
            out.line(format_args!(
                "{:<25} {:<20} {:<20} {}\n", label, soft, hard, units
            ));
        }
    }
    Ok(())
}

fn emit_meminfo(out: &mut Sink) {
    let s = crate::pmm::stats();
    // `free` is the PMM's free-byte count and the page cache holds file pages
    // that are reclaimable, so `MemAvailable` is free plus resident cache.
    // Reporting `Cached: 0` while this kernel holds a live page cache was the
    // same fabrication as `sysinfo`'s old `procs = 1`: every monitoring tool
    // saw a system whose cache was empty no matter what it had read.
    let pc = crate::vfs::pagecache_stats();
    let page_kb = crate::pmm::PAGE / 1024;
    let cached_kb = pc.resident_pages.saturating_mul(page_kb);
    let dirty_kb = pc.dirty_pages.saturating_mul(page_kb);
    let avail = s.free.saturating_add(pc.resident_pages.saturating_mul(crate::pmm::PAGE));
    out.line(format_args!("MemTotal:       {} kB\n", s.total / 1024));
    out.line(format_args!("MemFree:        {} kB\n", s.free / 1024));
    out.line(format_args!("MemAvailable:   {} kB\n", avail / 1024));
    // There is no separate block-buffer cache: `read_sectors` stages into a
    // driver scratch buffer and file data lives in the page cache, so a
    // nonzero `Buffers` would be invented.
    out.line(format_args!("Buffers:        0 kB\n"));
    out.line(format_args!("Cached:         {} kB\n", cached_kb));
    // Swap totals come from the live area table.  Swapped-in pages are not
    // kept in an additional cache, so `SwapCached` is a real zero; `Writeback`
    // is zero because writes are synchronous (no writeback daemon).
    let (swap_total_kb, swap_used_kb) = crate::swap::totals_kb();
    out.line(format_args!("SwapCached:     0 kB\n"));
    out.line(format_args!(
        "SwapTotal:      {} kB\n",
        swap_total_kb
    ));
    out.line(format_args!(
        "SwapFree:       {} kB\n",
        swap_total_kb.saturating_sub(swap_used_kb)
    ));
    out.line(format_args!("Dirty:          {} kB\n", dirty_kb));
    out.line(format_args!("Writeback:      0 kB\n"));
    // `AnonPages`, `Mapped` and `Shmem` are summed over live Linux address
    // spaces from the same page-table walk `/proc/<pid>/status` uses, so a
    // reader adding up per-process RssAnon/RssFile/RssShmem sees the system
    // total.  There is no LRU, so `Active`/`Inactive` would need an eviction
    // list this kernel does not keep; they are omitted rather than reported
    // as a false split of the cache.
    let (mut anon_pages, mut file_pages, mut shmem_pages) = (0u64, 0u64, 0u64);
    unsafe {
        for i in 0..sched::MAX_TASKS as u32 {
            if let Some(t) = sched::task_mut(i) {
                if (*t).used != 0 && (*t).abi == 1 && (*t).mm_held != 0 {
                    let live = !matches!((*t).state, sched::TASK_ZOMBIE);
                    if live {
                        let (a, f, s) = crate::linux::proc_rss_breakdown((*t).pml4, true);
                        anon_pages = anon_pages.saturating_add(a);
                        file_pages = file_pages.saturating_add(f);
                        shmem_pages = shmem_pages.saturating_add(s);
                    }
                }
            }
        }
    }
    out.line(format_args!(
        "AnonPages:      {} kB\n",
        anon_pages.saturating_mul(page_kb)
    ));
    out.line(format_args!(
        "Mapped:         {} kB\n",
        file_pages.saturating_mul(page_kb)
    ));
    out.line(format_args!(
        "Shmem:          {} kB\n",
        shmem_pages.saturating_mul(page_kb)
    ));
    // Kernel stack pages: every live task owns a 64 KiB slot with 15 usable
    // pages (one guard page is unmapped), the same count `vmstat` reports.
    let kstack_kb = (sched::task_count() as u64)
        .saturating_mul(15)
        .saturating_mul(page_kb);
    out.line(format_args!("KernelStack:    {} kB\n", kstack_kb));
    // `Slab`/`SReclaimable`/`SUnreclaim` describe a slab allocator; the kernel
    // heap is a buddy-backed allocator with no reclaimable object cache, so it
    // reports zero rather than a made-up split.  `PageTables` likewise has no
    // per-page accounting yet.
    out.line(format_args!("Slab:           0 kB\n"));
    out.line(format_args!("SReclaimable:   0 kB\n"));
    out.line(format_args!("SUnreclaim:     0 kB\n"));
    out.line(format_args!("KReclaimable:   0 kB\n"));
    // No vmalloc, huge pages, NFS writeback or bounce buffers exist.  These
    // zeros are the real state of those subsystems, not placeholders.
    out.line(format_args!("NFS_Unstable:   0 kB\n"));
    out.line(format_args!("Bounce:         0 kB\n"));
    out.line(format_args!("WritebackTmp:   0 kB\n"));
    out.line(format_args!("VmallocTotal:   0 kB\n"));
    out.line(format_args!("VmallocUsed:    0 kB\n"));
    out.line(format_args!("VmallocChunk:   0 kB\n"));
    out.line(format_args!("HugePages_Total:       0\n"));
    out.line(format_args!("HugePages_Free:        0\n"));
    out.line(format_args!("HugePages_Rsvd:        0\n"));
    out.line(format_args!("HugePages_Surp:        0\n"));
    out.line(format_args!("Hugepagesize:       2048 kB\n"));
    out.line(format_args!("DirectMap4k:        0 kB\n"));
    out.line(format_args!("DirectMap2M:        0 kB\n"));
    out.line(format_args!("DirectMap1G:        0 kB\n"));
    // PageTables is the live count for the calling address space only; a
    // system-wide reverse walk would need per-mm accounting this kernel does
    // not keep.  The field is present and labelled here rather than invented.
    let pte_kb = unsafe {
        if let Some(t) = sched::task_mut(self_pid()) {
            if (*t).abi == 1 && (*t).mm_held != 0 {
                count_page_table_pages((*t).pml4) * (PAGE / 1024)
            } else {
                0
            }
        } else {
            0
        }
    };
    out.line(format_args!("PageTables:     {} kB\n", pte_kb));
    let mut committed = 0u64;
    unsafe {
        for i in 0..sched::MAX_TASKS as u32 {
            if let Some(t) = sched::task_mut(i) {
                if (*t).used != 0 && (*t).abi == 1 && (*t).mm_held != 0 {
                    committed = committed
                        .saturating_add(crate::linux::proc_committed_bytes((*t).pml4));
                }
            }
        }
    }
    let commit_limit = s.total.saturating_add(0);
    out.line(format_args!("CommitLimit:    {} kB\n", commit_limit / 1024));
    out.line(format_args!("Committed_AS:   {} kB\n", committed / 1024));
    // FerrumOS extensions consumed by `tests/linux/pagecache_probe.c`; Linux
    // emits these too, and a tool that wants the raw page counts gets them
    // without converting through kB.
    out.line(format_args!("PageCache:      {} kB\n", cached_kb));
}

/// FerrumOS extension used by `tests/linux/pagecache_probe.c`.  Every
/// counter is read live from the VFS page cache under its lock.
fn emit_pagecache(out: &mut Sink) {
    let s = crate::vfs::pagecache_stats();
    out.line(format_args!(
        "capacity_pages={} resident_pages={} dirty_pages={} mapped_refs={} \
         removed_pages={} hits={} misses={} readahead={} evictions={} \
         invalidations={} writebacks={} write_errors={}\n",
        s.capacity_pages, s.resident_pages, s.dirty_pages, s.mapped_refs,
        s.removed_pages, s.hits, s.misses, s.readahead, s.evictions,
        s.invalidations, s.writebacks, s.write_errors));
}

/// One line per live FerrumFS2 mount: the committed generation/sequence and
/// the block accounting.  A workload measures its own commit cost by sampling
/// the `sequence` line before and after; `batching=1 batch_owner=<pid>` means
/// a grouped transaction is open (only the owner may finish it).
fn emit_ffs2stat(out: &mut Sink) {
    crate::mount::ffs2_for_each(|m| {
        out.line(format_args!(
            "mount={} point={} generation={} sequence={} commits={} \
             total_blocks={} free_blocks={} batching={} batch_owner={}\n",
            m.mount,
            core::str::from_utf8(&m.point[..m.point_len as usize]).unwrap_or("?"),
            m.generation,
            m.sequence,
            m.sequence,
            m.total_blocks,
            m.free_blocks,
            if m.batching { 1 } else { 0 },
            m.batch_owner,
        ));
    });
}

/// CPUID.(EAX=1):EDX feature bits that `/proc/cpuinfo` reports after the
/// always-present baseline.  Names match Linux so engines that parse the file
/// see the same strings.
const CPUID_LEAF1_EDX_FLAGS: [(u32, &str); 21] = [
    (0, "fpu"), (1, "vme"), (2, "de"), (3, "pse"), (4, "tsc"), (5, "msr"),
    (6, "pae"), (7, "mce"), (8, "cx8"), (9, "apic"), (11, "sep"), (12, "mtrr"),
    (13, "pge"), (14, "mca"), (15, "cmov"), (16, "pat"), (17, "pse36"),
    (19, "clflush"), (23, "mmx"), (24, "fxsr"), (25, "sse"),
];

/// CPUID.(EAX=1):ECX feature bits.
const CPUID_LEAF1_ECX_FLAGS: [(u32, &str); 23] = [
    (0, "sse3"), (1, "pclmulqdq"), (2, "dtes64"), (3, "monitor"),
    (4, "ds_cpl"), (5, "vmx"), (6, "smx"), (7, "est"), (8, "tm2"),
    (9, "ssse3"), (10, "cnxt_id"), (11, "sdbg"), (12, "fma"), (13, "cx16"),
    (14, "xtpr"), (15, "pdcm"), (17, "pcid"), (18, "dca"), (19, "sse4_1"),
    (20, "sse4_2"), (21, "x2apic"), (22, "movbe"), (23, "popcnt"),
];

/// CPUID.(EAX=7,ECX=0):EBX feature bits.
const CPUID_LEAF7_EBX_FLAGS: [(u32, &str); 12] = [
    (0, "fsgsbase"), (1, "tsc_adjust"), (3, "bmi1"), (5, "avx2"),
    (7, "smep"), (8, "bmi2"), (9, "erms"), (10, "invpcid"), (16, "avx512f"),
    (18, "rdseed"), (19, "adx"), (20, "smap"),
];

/// CPUID.(EAX=7,ECX=0):ECX feature bits.
const CPUID_LEAF7_ECX_FLAGS: [(u32, &str); 4] = [
    (1, "avx512vbmi"), (6, "avx512_vbmi2"), (8, "gfni"), (24, "avx512_prefetchwt1"),
];

/// CPUID.(EAX=8000_0001):EDX feature bits.
const CPUID_EXT_EDX_FLAGS: [(u32, &str); 6] = [
    (11, "syscall"), (20, "nx"), (26, "pdpe1gb"), (27, "rdtscp"),
    (29, "lm"), (31, "3dnowprefetch"),
];

fn put_flag(out: &mut Sink, name: &str) {
    out.put(b" ");
    out.put(name.as_bytes());
}

fn emit_cpuinfo(out: &mut Sink) {
    let online = crate::smp::online_count().max(1);
    let vendor = crate::cpu::cpu_vendor();
    let vendor = core::str::from_utf8(&vendor).unwrap_or("?");
    let brand = crate::cpu::brand_str();
    let f = crate::cpu::features();
    let r1 = unsafe { core::arch::x86_64::__cpuid(1) };
    let stepping = r1.eax & 0xf;
    let model = ((r1.eax >> 4) & 0xf) | (((r1.eax >> 16) & 0xf) << 4);
    let family = ((r1.eax >> 8) & 0xf) + ((r1.eax >> 20) & 0xff);
    let mhz = if crate::pit::tsc_hz() != 0 {
        crate::pit::tsc_hz() / 1_000_000
    } else {
        0
    };
    for cpu in 0..crate::smp::MAX_CPUS {
        if !crate::smp::is_online(cpu) {
            continue;
        }
        out.line(format_args!("\n"));
        out.line(format_args!("processor\t: {}\n", cpu));
        out.line(format_args!("vendor_id\t: {}\n", vendor));
        out.line(format_args!("cpu family\t: {}\n", family));
        out.line(format_args!("model\t\t: {}\n", model));
        out.line(format_args!("model name\t: {}\n", brand));
        out.line(format_args!("stepping\t: {}\n", stepping));
        out.line(format_args!("cpu MHz\t\t: {}\n", mhz));
        out.line(format_args!("cache size\t: 0 KB\n"));
        out.line(format_args!("physical id\t: 0\n"));
        out.line(format_args!("siblings\t: {}\n", online));
        out.line(format_args!("core id\t\t: {}\n", cpu));
        out.line(format_args!("cpu cores\t: {}\n", online));
        // Real CPUID-derived flags, using Linux's names.  A modern JS engine
        // (SpiderMonkey) and WebRender probe these at runtime to pick their
        // code paths; a hardcoded "fpu fxsr sse sse2" list makes every guest
        // look like an early Pentium 4.
        out.put(b"flags\t\t:");
        for (bit, name) in CPUID_LEAF1_EDX_FLAGS {
            if r1.edx & (1 << bit) != 0 {
                put_flag(out, name);
            }
        }
        for (bit, name) in CPUID_LEAF1_ECX_FLAGS {
            if r1.ecx & (1 << bit) != 0 {
                put_flag(out, name);
            }
        }
        let max_leaf = unsafe { core::arch::x86_64::__cpuid(0) }.eax;
        if max_leaf >= 7 {
            let r7 = unsafe { core::arch::x86_64::__cpuid(7) };
            for (bit, name) in CPUID_LEAF7_EBX_FLAGS {
                if r7.ebx & (1 << bit) != 0 {
                    put_flag(out, name);
                }
            }
            for (bit, name) in CPUID_LEAF7_ECX_FLAGS {
                if r7.ecx & (1 << bit) != 0 {
                    put_flag(out, name);
                }
            }
        }
        let ext_max = unsafe { core::arch::x86_64::__cpuid(0x8000_0000) }.eax;
        if ext_max >= 0x8000_0001 {
            let e1 = unsafe { core::arch::x86_64::__cpuid(0x8000_0001) };
            for (bit, name) in CPUID_EXT_EDX_FLAGS {
                if e1.edx & (1 << bit) != 0 {
                    put_flag(out, name);
                }
            }
        }
        out.put(b"\n");
        out.line(format_args!("bogomips\t: {}.00", mhz * 2));
        out.line(format_args!("clflush size\t: 64"));
        out.line(format_args!("cache_alignment\t: 64"));
        out.line(format_args!("address sizes\t: 36 bits physical, 48 bits virtual"));
        out.line(format_args!("power management:"));
        let _ = &f;
    }
}

fn emit_version(out: &mut Sink) {
    out.line(format_args!(
        "Linux version {} (ferrum@ferrum) (rustc) #1 SMP PREEMPT FerrumOS\n",
        crate::KERNEL_RELEASE
    ));
}

fn emit_uptime(out: &mut Sink) {
    let ms = crate::pit::uptime_ms();
    let secs = ms / 1000;
    let centis = (ms % 1000) / 10;
    // The second field is total idle CPU time, summed over CPUs as Linux does.
    // It used to be a documented zero, which meant a tool computing
    //   utilisation = 1 - (idle_delta / uptime_delta)
    // always reported 100 % busy.  `cpu_time_totals` returns PIT ticks (1 kHz),
    // so the figure is converted to seconds with centisecond precision like the
    // uptime itself.
    let (_, _, idle_ticks) = crate::sched::cpu_time_totals();
    let idle_secs = idle_ticks / 1000;
    let idle_centis = (idle_ticks % 1000) / 10;
    out.line(format_args!("{}.{:02} {}.{:02}\n", secs, centis, idle_secs, idle_centis));
}

unsafe fn emit_loadavg(out: &mut Sink) {
    let mut runnable = 0u32;
    let mut total = 0u32;
    let mut last = 0u32;
    for i in 0..sched::MAX_TASKS as u32 {
        if let Some(t) = sched::task_mut(i) {
            if (*t).used == 0 {
                continue;
            }
            total += 1;
            if matches!((*t).state, sched::TASK_READY | sched::TASK_RUNNING) {
                runnable += 1;
            }
            if (*t).id > last {
                last = (*t).id;
            }
        }
    }
    // The three averages used to be synthetic zeros.  They are now real
    // exponentially decaying runnable averages sampled by the scheduler every
    // 5 s with Linux's own fixed-point constants, so `uptime`, `top` and
    // monitoring agents see figures with the same meaning and time constants
    // as a Linux system.  The runnable/total pair and last pid are live.
    let la = sched::loadavg_milli();
    out.line(format_args!(
        "{}.{:02} {}.{:02} {}.{:02} {}/{} {}\n",
        la[0] / 1000, (la[0] % 1000) / 10,
        la[1] / 1000, (la[1] % 1000) / 10,
        la[2] / 1000, (la[2] % 1000) / 10,
        runnable,
        total,
        last
    ));
}

fn emit_mounts(out: &mut Sink) {
    for i in 0..crate::mount::MAX_MOUNTS {
        let Some(s) = crate::mount::summary(i as u8) else {
            continue;
        };
        // `/proc/mounts` is `/proc/self/mountinfo` in fstab form: the option
        // list carries the policy bits the VFS really enforces (mount.rs
        // `mount_flags`), not a fixed `rw,relatime` string.  A tool that
        // checks `noexec` or `ro` against this row must see the same answer
        // the VFS applies at open/exec time.
        let (ro, nosuid, noexec) = crate::mount::mount_flags(i as u8).unwrap_or((false, false, false));
        let mut opts = [0u8; 96];
        let mut n = 0usize;
        let mut push = |n: &mut usize, s: &[u8]| {
            if *n < opts.len() {
                let k = s.len().min(opts.len() - *n);
                opts[*n..*n + k].copy_from_slice(&s[..k]);
                *n += k;
            }
        };
        push(&mut n, if ro || !s.rw { b"ro" } else { b"rw" });
        push(&mut n, b",relatime");
        if nosuid {
            push(&mut n, b",nosuid");
        }
        if noexec {
            push(&mut n, b",noexec");
        }
        let optstr = core::str::from_utf8(&opts[..n]).unwrap_or("rw");
        out.line(format_args!(
            "{} {} {} {} 0 0\n",
            if s.source_str() == "-" { "rootfs" } else { s.source_str() },
            s.point_str(),
            s.kind.name(),
            optstr
        ));
    }
}

fn emit_mountinfo(out: &mut Sink) {
    for i in 0..crate::mount::MAX_MOUNTS {
        let Some(s) = crate::mount::summary(i as u8) else {
            continue;
        };
        let source = if s.source_str() == "-" { "rootfs" } else { s.source_str() };
        // Parent id is the longest proper mount-point prefix, or 0 for the
        // root mount.  This is the same flat-table relationship `statmount`
        // uses; the VFS has no per-mount parent pointer.
        let point = s.point_str();
        let mut parent = 0u64;
        let mut best = 0usize;
        if i != 0 {
            for j in 0..crate::mount::MAX_MOUNTS {
                if j == i {
                    continue;
                }
                let Some(o) = crate::mount::summary(j as u8) else { continue };
                let p = o.point_str();
                if p.len() < point.len()
                    && point.starts_with(p)
                    && (p == "/" || point.as_bytes().get(p.len()) == Some(&b'/'))
                    && p.len() > best
                {
                    best = p.len();
                    parent = j as u64 + 1;
                }
            }
        }
        let (maj, min) = crate::mount::dev_decode(s.dev);
        let (ro, nosuid, noexec) =
            crate::mount::mount_flags(i as u8).unwrap_or((false, false, false));
        let mut mopts = [0u8; 96];
        let mut mn = 0usize;
        let mut pushm = |n: &mut usize, s: &[u8]| {
            if *n < mopts.len() {
                let k = s.len().min(mopts.len() - *n);
                mopts[*n..*n + k].copy_from_slice(&s[..k]);
                *n += k;
            }
        };
        // The per-mount options field, then the superblock options field.
        // Both carry the same policy bits in this kernel because every mount
        // has its own superblock instance.
        pushm(&mut mn, if ro || !s.rw { b"ro" } else { b"rw" });
        pushm(&mut mn, b",relatime");
        if nosuid {
            pushm(&mut mn, b",nosuid");
        }
        if noexec {
            pushm(&mut mn, b",noexec");
        }
        let moptstr = core::str::from_utf8(&mopts[..mn]).unwrap_or("rw");
        out.line(format_args!(
            "{} {} {}:{} / {} {} - {} {} {}\n",
            i + 1,
            parent,
            maj,
            min,
            point,
            moptstr,
            s.kind.name(),
            source,
            if ro || !s.rw { "ro" } else { "rw" }
        ));
    }
}

fn emit_filesystems(out: &mut Sink) {
    out.line(format_args!("nodev\tproc\n"));
    out.line(format_args!("nodev\ttmpfs\n"));
    out.line(format_args!("nodev\tdevtmpfs\n"));
    out.line(format_args!("\tferrumfs2\n"));
    out.line(format_args!("\tfat32\n"));
    out.line(format_args!("\text4\n"));
    out.line(format_args!("\texfat\n"));
    out.line(format_args!("\tntfs\n"));
}

fn emit_proc_stat(out: &mut Sink) {
    // Linux's `cpu` line is: user nice system idle iowait irq softirq steal
    // guest guest_nice, in USER_HZ ticks.  The PIT runs at 1 kHz, so every
    // figure is divided by 10, the same conversion `/proc/<pid>/stat` and
    // `times(2)` use.  The columns this kernel does not account for stay 0.
    let (user, sys, idle) = crate::sched::cpu_time_totals();
    out.line(format_args!(
        "cpu  {} 0 {} {} 0 0 0 0 0 0\n",
        user / 10,
        sys / 10,
        idle / 10
    ));
    for cpu in 0..crate::smp::MAX_CPUS {
        if !crate::smp::is_online(cpu) {
            continue;
        }
        let (u, s, i) = crate::smp::cpu_tick_split(cpu);
        out.line(format_args!(
            "cpu{} {} 0 {} {} 0 0 0 0 0 0\n",
            cpu,
            u / 10,
            s / 10,
            i / 10
        ));
    }
    out.line(format_args!("intr {}\n", crate::irq::total_count()));
    out.line(format_args!("ctxt {}\n", crate::sched::switch_total()));
    out.line(format_args!("btime {}\n", crate::rtc::boot_unix_seconds()));
    out.line(format_args!("processes {}\n", crate::sched::forks_total()));
    let (running, blocked) = crate::sched::runnable_blocked();
    out.line(format_args!("procs_running {}\n", running));
    out.line(format_args!("procs_blocked {}\n", blocked));
}

/// `/proc/interrupts`: the live per-vector, per-CPU delivery counts.
///
/// The first column is the IRQ number for a legacy line and the vector name
/// (or `vecN`) for an MSI/LAPIC vector.  `irq::cpu_count` is incremented in
/// the IDT entry path on the CPU that took the interrupt, so the per-CPU
/// columns are observations rather than a total divided by the CPU count.
fn emit_interrupts(out: &mut Sink) {
    let ncpu = crate::smp::online_count().max(1);
    out.put(b"           ");
    for cpu in 0..ncpu {
        out.line(format_args!("{:>10}", format_args!("CPU{}", cpu)));
    }
    out.put(b"\n");
    for v in 0..=255u8 {
        let src = crate::irq::source(v as u64);
        let count = crate::irq::count(v);
        let legacy = (32..48).contains(&v);
        let used = !matches!(src, crate::irq::Source::Unused) || count != 0;
        if !used {
            continue;
        }
        if legacy {
            out.line(format_args!("{:>3}:", v - 32));
        } else {
            let name = crate::irq::name(v);
            if name.is_empty() {
                out.line(format_args!("vec{}:", v));
            } else {
                out.line(format_args!("{}:", name));
            }
        }
        for cpu in 0..ncpu {
            out.line(format_args!("{:>10}", crate::irq::cpu_count(v, cpu as usize)));
        }
        let chip = match src {
            crate::irq::Source::Pic => "XT-PIC",
            crate::irq::Source::Ioapic => "IO-APIC",
            crate::irq::Source::Msi => "PCI-MSI",
            crate::irq::Source::Timer => "LOC",
            crate::irq::Source::Resched => "RES",
            crate::irq::Source::Tlb => "TLB",
            crate::irq::Source::Spurious => "SPU",
            crate::irq::Source::Unused => "",
        };
        let name = crate::irq::name(v);
        if legacy {
            out.line(format_args!("   {}  {:<16} {}\n", chip, "0-edge", name));
        } else {
            out.line(format_args!("   {}  {:<16}\n", chip, name));
        }
    }
}

/// `/proc/softirqs`: the per-CPU deferred-work table.
///
/// This kernel has no softirq layer: network receive, USB polling and timer
/// work run directly in interrupt or PIT context.  The standard rows are
/// present with their real value (zero) so a tool that parses the table sees
/// the same shape as Linux; there is no deferred-work counter to invent.
fn emit_softirqs(out: &mut Sink) {
    let ncpu = crate::smp::online_count().max(1);
    out.put(b"                    ");
    for cpu in 0..ncpu {
        out.line(format_args!("{:>10}", format_args!("CPU{}", cpu)));
    }
    out.put(b"\n");
    for name in [
        "HI", "TIMER", "NET_TX", "NET_RX", "BLOCK", "IRQ_POLL", "TASKLET", "SCHED",
        "HRTIMER", "RCU",
    ] {
        out.line(format_args!("{:<16}", name));
        for _ in 0..ncpu {
            out.line(format_args!("{:>10}", 0));
        }
        out.put(b"\n");
    }
}

// ---------------------------------------------------------------------------
// /proc/net: read-only IPv4/IPv6 interface, route, ARP and TCP views
// ---------------------------------------------------------------------------
//
// Linux tools and Firefox enumerate interfaces and sockets through these files
// (`netstat`, `ss`, `ip -6 addr` fallbacks, Gecko's network probes).  Every
// field is generated from the live `net` snapshot under its own lock, so a
// read never returns stale data.  Formats follow Linux byte order: the 32-bit
// address and port columns are the in-memory little-endian values printed as
// hex, which is why a dotted-quad has to be byte-swapped relative to the
// numeric `>> 24` form used inside the stack.

/// Print one 16-byte IPv6 address as 32 lowercase hex digits.
fn ipv6_hex(a: &[u8; 16]) -> ([u8; 32], usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [0u8; 32];
    for (i, b) in a.iter().enumerate() {
        out[i * 2] = HEX[(b >> 4) as usize];
        out[i * 2 + 1] = HEX[(b & 0xf) as usize];
    }
    (out, 32)
}

/// IPv6 scope code as `/proc/net/if_inet6` reports it (Linux `IPV6_ADDR_*`).
fn ipv6_scope(a: &[u8; 16]) -> u32 {
    if a == &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1] {
        0x10 // IPV6_ADDR_LOOPBACK
    } else if a[0] == 0xfe && (a[1] & 0xc0) == 0x80 {
        0x20 // IPV6_ADDR_LINKLOCAL
    } else {
        0x00 // IPV6_ADDR_UNIVERSE_GLOBAL
    }
}

/// `/proc/net/dev`.  Two header lines then one row per present interface, in
/// the Linux column order.  A VLAN is a row like any other, matching the
/// per-interface counters the stack keeps.
fn emit_net_dev(out: &mut Sink) {
    out.put(b"Inter-|   Receive                                                |  Transmit\n");
    out.put(b" face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n");
    // Linux always lists loopback first.  `iface_snapshot` deliberately holds
    // only NIC-backed interfaces (lo owns no hardware), so without this row
    // `ip -s link`, `netstat -i` and ifconfig would not see loopback traffic
    // at all even though the stack counts it in `net::lo_counters`.
    {
        let (rxp, rxb, txp, txb) = crate::net::lo_counters();
        out.line(format_args!(
            "{:>6}: {:>8} {:>8} 0 0 0 0 0 0 {:>8} {:>8} 0 0 0 0 0 0\n",
            "lo", rxb, rxp, txb, txp
        ));
    }
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for f in rows[..n].iter() {
        let name = f.name_str();
        // No per-queue drop/fifo/frame/compressed/multicast accounting exists
        // here, so those columns are zero exactly as the stack reports them.
        out.line(format_args!(
            "{:>6}: {:>8} {:>8} {:>4} {:>4} 0 0 0 0 {:>8} {:>8} {:>4} {:>4} 0 0 0 0\n",
            name,
            f.rx_bytes,
            f.rx_packets,
            f.rx_tagged_drops,
            f.rx_tagged_drops,
            f.tx_bytes,
            f.tx_packets,
            f.tx_errors,
            f.tx_errors,
        ));
    }
}

/// `/proc/net/if_inet6`: `<addr> <ifindex> <prefix len> <scope> <flags> <dev>`.
/// Only addresses that are actually configured appear.
fn emit_net_if_inet6(out: &mut Sink) {
    // The kernel's global interface indices are the ones sysfs/netlink expose:
    // eth0 = 1 and lo = 2.  A VLAN row has IPv6 state but no separately
    // assigned global ifindex in this stack, so it is not invented here; the
    // physical row still appears.
    out.put(b"00000000000000000000000000000001 02 80 10 80       lo\n");
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for f in rows[..n].iter() {
        if f.name_str() != "eth0" {
            continue;
        }
        if f.ipv6_ll_valid != 0 {
            let (hex, len) = ipv6_hex(&f.ipv6_ll);
            let text = core::str::from_utf8(&hex[..len]).unwrap_or("");
            out.line(format_args!(
                "{} 01 40 {:02x} 80 {:>8}\n",
                text,
                ipv6_scope(&f.ipv6_ll),
                f.name_str()
            ));
        }
        if f.ipv6_global_valid != 0 {
            let (hex, len) = ipv6_hex(&f.ipv6_global);
            let text = core::str::from_utf8(&hex[..len]).unwrap_or("");
            let plen = if f.ipv6_prefix_len == 0 { 64 } else { f.ipv6_prefix_len };
            out.line(format_args!(
                "{} 01 {:02x} 00 80 {:>8}\n",
                text,
                plen,
                f.name_str()
            ));
        }
    }
}

/// `/proc/net/tcp` (and `tcp6`).  Addresses and ports are the in-memory
/// little-endian values in hex, so an IPv4 address is byte-swapped relative to
/// its dotted form; the state column is the Linux `TCP_*` code from
/// `net::tcp_state_proc_code`.
fn emit_net_tcp(out: &mut Sink, want_v6: bool) {
    out.put(b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n");
    // Rows are paged by slot so a full 1024-socket table never needs a
    // table-sized stack array here.
    const BATCH: usize = 16;
    let mut rows = [crate::net::TcpSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    let mut sl = 0usize;
    loop {
        let (n, next) = crate::net::tcp_sock_snapshot_from(start, &mut rows);
        for r in rows[..n].iter() {
            let is_v6 = r.family == crate::net::AF_INET6;
            if is_v6 != want_v6 {
                sl += 1;
                continue;
            }
            let family_bits = if is_v6 { "0000000000000000" } else { "" };
            if is_v6 {
                let (lh, ll) = ipv6_hex(&r.local_ip6);
                let (rh, rl) = ipv6_hex(&r.remote_ip6);
                out.line(format_args!(
                    "{:>4}: {}{:04X} {}{:04X} {:02X} 00000000:00000000 00:00000000 00000000 0 0 {}\n",
                    sl,
                    core::str::from_utf8(&lh[..ll]).unwrap_or(""),
                    r.local_port,
                    core::str::from_utf8(&rh[..rl]).unwrap_or(""),
                    r.remote_port,
                    crate::net::tcp_state_proc_code(r.state),
                    socket_inode(r.slot as u64),
                ));
            } else {
                out.line(format_args!(
                    "{:>4}: {:08X}:{:04X} {:08X}:{:04X} {:02X} 00000000:00000000 00:00000000 00000000 0 0 {}\n",
                    sl,
                    r.local_ip.swap_bytes(),
                    r.local_port,
                    r.remote_ip.swap_bytes(),
                    r.remote_port,
                    crate::net::tcp_state_proc_code(r.state),
                    socket_inode(r.slot as u64),
                ));
            }
            let _ = family_bits;
            sl += 1;
        }
        if next >= 1024 || n == 0 {
            break;
        }
        start = next;
    }
}

/// `/proc/net/udp` (and `udp6`).  Linux's column layout: the local and remote
/// addresses carry no state traffic here, so the timer/retransmit columns are
/// zero and the state column is `07` (TCP_CLOSE) exactly as Linux prints an
/// unconnected UDP socket.
fn emit_net_udp(out: &mut Sink, want_v6: bool) {
    out.put(b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n");
    const BATCH: usize = 16;
    let mut rows = [crate::net::UdpSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    let mut sl = 0usize;
    loop {
        let (n, next) = crate::net::udp_sock_snapshot_from(start, &mut rows);
        for r in rows[..n].iter() {
            let is_v6 = r.family == crate::net::AF_INET6;
            if is_v6 != want_v6 {
                sl += 1;
                continue;
            }
            if is_v6 {
                let (lh, ll) = ipv6_hex(&r.local_ip6);
                let (rh, rl) = ipv6_hex(&r.remote_ip6);
                out.line(format_args!(
                    "{:>4}: {}{:04X} {}{:04X} 07 00000000:{:08X} 00:00000000 00000000 0 0 {} 2 0 0\n",
                    sl,
                    core::str::from_utf8(&lh[..ll]).unwrap_or(""),
                    r.local_port,
                    core::str::from_utf8(&rh[..rl]).unwrap_or(""),
                    r.remote_port,
                    r.rx_count,
                    socket_inode(r.slot as u64),
                ));
            } else {
                out.line(format_args!(
                    "{:>4}: {:08X}:{:04X} {:08X}:{:04X} 07 00000000:{:08X} 00:00000000 00000000 0 0 {} 2 0 0\n",
                    sl,
                    r.local_ip.swap_bytes(),
                    r.local_port,
                    r.remote_ip.swap_bytes(),
                    r.remote_port,
                    r.rx_count,
                    socket_inode(r.slot as u64),
                ));
            }
            sl += 1;
        }
        if n == 0 {
            break;
        }
        start = next;
    }
}

/// `/proc/net/unix`.  Linux's layout is `Num RefCount Protocol Flags Type St
/// Inode Path`.  This stack has no inode for a socket, so the inode column is
/// `0`; the flags column reports the two state bits Linux uses there
/// (`0x00010000` = ACC, `0x00020000` = W, both set for a listening endpoint)
/// and the path is the bound name, or a lone `@` for an unbound socket.
fn emit_net_unix(out: &mut Sink) {
    out.put(b"Num       RefCount Protocol Flags    Type St Inode Path\n");
    const BATCH: usize = 16;
    let mut rows = [crate::unix_socket::UnixSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    loop {
        let (n, next) = crate::unix_socket::unix_sock_snapshot_from(start, &mut rows);
        for r in rows[..n].iter() {
            let flags = if r.listening { 0x0001_0000u32 } else { 0 };
            // Linux's St column is SS_UNCONNECTED (01), SS_CONNECTING (02),
            // SS_CONNECTED (03) or SS_DISCONNECTING (04).
            let st = if r.connected {
                3u32
            } else if r.listening {
                1u32
            } else {
                1u32
            };
            if r.namelen == 0 {
                out.line(format_args!(
                    "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} {} @\n",
                    r.slot,
                    2u32,
                    0u32,
                    flags,
                    r.sock_type as u32,
                    st,
                    socket_inode(r.slot as u64),
                ));
            } else {
                let nl = (r.namelen as usize).min(r.name.len());
                let name = core::str::from_utf8(&r.name[..nl]).unwrap_or("");
                // An abstract name starts with NUL; Linux prints it with an
                // `@` prefix.  A NUL inside a printable name is not possible
                // for a filesystem path, so the first byte is authoritative.
                if r.name[0] == 0 {
                    out.line(format_args!(
                        "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} {} @{}\n",
                        r.slot,
                        2u32,
                        0u32,
                        flags,
                        r.sock_type as u32,
                        st,
                        socket_inode(r.slot as u64),
                        &name[1..],
                    ));
                } else {
                    out.line(format_args!(
                        "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} {} {}\n",
                        r.slot,
                        2u32,
                        0u32,
                        flags,
                        r.sock_type as u32,
                        st,
                        socket_inode(r.slot as u64),
                        name,
                    ));
                }
            }
        }
        if n == 0 || next >= crate::unix_socket::MAX_ENDPOINTS {
            break;
        }
        start = next;
    }
}

/// `/proc/net/route`: the per-interface on-link route plus the default route,
/// in Linux's little-endian hex columns.  This stack has no routing table
/// beyond per-interface destination/gateway, so the two rows are the honest
/// content; there is no policy routing to report.
/// `/proc/partitions`: Linux's `major minor #blocks name` table, read by
/// `fdisk`, `sfdisk`, `lsblk` fallbacks and partitioning scripts.
///
/// Minor numbering is `240:<block device index>` for whole disks and
/// `240:<MAX_DEVICES + volume index>` for partitions, which is the same
/// device-number scheme `sysfs` publishes, so a tool that cross-references
/// `/proc/partitions` with `/sys/dev/block` sees one device, not two.  Sizes
/// are 1 KiB blocks like Linux.
fn emit_partitions(out: &mut Sink) {
    const BLOCK_MAJOR: u16 = 240;
    out.put(b"major minor  #blocks  name\n");
    let ndev = crate::block::device_count();
    for di in 0..ndev {
        let Some(d) = crate::block::device(di) else { continue };
        let kib = (d.sectors as u128)
            .saturating_mul(d.sector_size as u128)
            .saturating_div(1024);
        out.line(format_args!(
            "{:>4} {:>5} {:>9} {}\n",
            BLOCK_MAJOR,
            di,
            kib.min(u64::MAX as u128) as u64,
            d.name_str()
        ));
        // Partitions of this disk, numbered the way Linux does: `<disk>N`.
        for vi in 0..crate::block::volume_count() {
            let Some(v) = crate::block::volume(vi) else { continue };
            if v.dev as usize != di || v.part == 0 {
                continue;
            }
            let pkib = (v.sectors as u128)
                .saturating_mul(d.sector_size as u128)
                .saturating_div(1024);
            out.line(format_args!(
                "{:>4} {:>5} {:>9} {}{}\n",
                BLOCK_MAJOR,
                crate::block::MAX_DEVICES + vi,
                pkib.min(u64::MAX as u128) as u64,
                d.name_str(),
                v.part,
            ));
        }
    }
}

/// `/proc/diskstats`: Linux's per-device I/O counter table.
///
/// The columns are `major minor name reads reads_merged sectors_read
/// ms_reading writes writes_merged sectors_written ms_writing ios_in_progress
/// ms_io weighted_ms_io`.  There is no request queue, so merges are genuinely
/// zero; read/write counts, sector totals, service milliseconds and in-flight
/// requests come from `block::io_stats`.  With no merging each completed
/// request has weight one, so `ms_io` and `weighted_ms_io` are the real
/// service time.
fn emit_diskstats(out: &mut Sink) {
    const BLOCK_MAJOR: u16 = 240;
    let ndev = crate::block::device_count();
    for di in 0..ndev {
        let Some(d) = crate::block::device(di) else { continue };
        let Some(s) = crate::block::io_stats(di) else { continue };
        // Linux reports sectors in 512-byte units regardless of the device's
        // logical sector size; `io_stats` counts logical sectors.
        let scale = (d.sector_size as u64) / 512;
        let ms = s.ms_reading.saturating_add(s.ms_writing);
        out.line(format_args!(
            "{:>4} {:>5} {} {} 0 {} {} {} 0 {} {} {} {} {}\n",
            BLOCK_MAJOR,
            di,
            d.name_str(),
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
        for vi in 0..crate::block::volume_count() {
            let Some(v) = crate::block::volume(vi) else { continue };
            if v.dev as usize != di || v.part == 0 {
                continue;
            }
            // Per-partition counters are not tracked separately; reporting the
            // whole-disk figures here would be a fabrication, so a partition
            // row carries zeros and says so by construction.
            out.line(format_args!(
                "{:>4} {:>5} {}{} 0 0 0 0 0 0 0 0 0 0 0\n",
                BLOCK_MAJOR,
                crate::block::MAX_DEVICES + vi,
                d.name_str(),
                v.part,
            ));
        }
    }
}

fn emit_net_route(out: &mut Sink) {
    out.put(b"Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n");
    // 127.0.0.0/8 is delivered internally by `is_loopback`, so the local route
    // is a real route even though no NIC owns it.  Without it `ip route` and
    // route lookups saw a table with no loopback path.
    out.put(b"lo\t0000007F\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0\n");
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for f in rows[..n].iter() {
        if f.ip == 0 && f.gw == 0 {
            continue;
        }
        let name = f.name_str();
        if f.gw != 0 {
            out.line(format_args!(
                "{}\t{:08X}\t{:08X}\t0003\t0\t0\t0\t{:08X}\t0\t0\t0\n",
                name,
                0u32.swap_bytes(),
                f.gw.swap_bytes(),
                0u32.swap_bytes(),
            ));
        }
        if f.ip != 0 {
            // On-link: destination is the interface network, gateway zero.
            let dest = f.ip & f.mask;
            out.line(format_args!(
                "{}\t{:08X}\t{:08X}\t0001\t0\t0\t0\t{:08X}\t0\t0\t0\n",
                name,
                dest.swap_bytes(),
                0u32.swap_bytes(),
                f.mask.swap_bytes(),
            ));
        }
    }
}

/// `/proc/net/arp`: live ARP entries from every present interface.
fn emit_net_arp(out: &mut Sink) {
    out.put(b"IP address       HW type     Flags       HW address            Mask     Device\n");
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for (i, f) in rows[..n].iter().enumerate() {
        let mut arp = [(0u32, [0u8; 6]); crate::netif::ARP_ENTRIES];
        let k = crate::net::arp_snapshot_if(i, &mut arp);
        for &(ip, mac) in arp[..k].iter() {
            out.line(format_args!(
                "{}.{}.{}.{}         0x1         0x2         {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}     *        {}\n",
                (ip >> 24) & 0xff,
                (ip >> 16) & 0xff,
                (ip >> 8) & 0xff,
                ip & 0xff,
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                f.name_str(),
            ));
        }
    }
}

unsafe fn emit_comm(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let mut name = [0u8; 64];
    let n = copy_task_name(t, &mut name);
    if n == 0 {
        let n2 = process_name(t, e.pid, &mut name);
        out.put(&name[..n2]);
    } else {
        out.put(&name[..n]);
    }
    out.put(b"\n");
    Ok(())
}

unsafe fn emit_fdinfo(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let table = task_fd_table(e.pid);
    if table.is_null() {
        return Err(EBADF);
    }
    let open = fdtable::acquire(table, e.arg as i32);
    if open.is_null() {
        return Err(EBADF);
    }
    let kind = (*open).kind;
    let node = (*open).node;
    let flags = (*open).flags;
    let pos = (*open).offset;
    let (mnt_id, ino) = if kind == crate::pipe::FD_FILE {
        let m = crate::vfs::node_mount(node).map(|m| m as u64 + 1).unwrap_or(0);
        let ino = crate::vfs::stat_info(node).map(|s| s.id).unwrap_or(0);
        (m, ino)
    } else {
        let ino = stat_fd(e.pid, e.arg).map(|s| s.ino).unwrap_or(0);
        (0, ino)
    };
    fdtable::open_put(open);
    out.line(format_args!("pos:\t{}\n", pos));
    out.line(format_args!("flags:\t{:o}\n", flags));
    out.line(format_args!("mnt_id:\t{}\n", mnt_id));
    out.line(format_args!("ino:\t{}\n", ino));
    Ok(())
}

unsafe fn emit_smaps(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let linux_mm = (*t).abi == 1 && (*t).mm_held != 0;
    crate::linux::proc_emit_smaps((*t).pml4, linux_mm, out);
    Ok(())
}

/// Linux-style driver name for a character major.  `/proc/devices` lists one
/// row per registered major, not one per device node; the names below are the
/// drivers this kernel really registers.
fn char_major_name(major: u16) -> Option<&'static str> {
    match major {
        1 => Some("mem"),
        5 => Some("tty"),
        10 => Some("misc"),
        13 => Some("input"),
        14 => Some("sound"),
        29 => Some("fb"),
        116 => Some("alsa"),
        226 => Some("drm"),
        _ => None,
    }
}

/// `/proc/devices`: the registered character and block major numbers.  Only
/// devices the devtmpfs/block layers actually expose are listed.
fn emit_devices(out: &mut Sink) {
    out.put(b"Character devices:\n");
    for id in 0..=u8::MAX {
        let Some(d) = crate::devfs::info(id as u16) else { continue };
        if !crate::devfs::visible(id as u16) {
            continue;
        }
        // Linux lists a driver once per major.  A major this kernel has no
        // name for falls back to its first visible node name, which is still
        // a real driver rather than a fabricated label.
        let mut duplicate = false;
        for j in 0..id {
            if let Some(o) = crate::devfs::info(j as u16) {
                if crate::devfs::visible(j as u16) && o.major == d.major {
                    duplicate = true;
                    break;
                }
            }
        }
        if duplicate {
            continue;
        }
        let name = char_major_name(d.major).unwrap_or(d.name);
        out.line(format_args!("{:>3} {}\n", d.major, name));
    }
    out.put(b"\nBlock devices:\n");
    for di in 0..crate::block::device_count() {
        if let Some(d) = crate::block::device(di) {
            out.line(format_args!("240 {}\n", d.name_str()));
        }
    }
}

/// `/proc/misc`: misc devices (major 10) from devtmpfs.
fn emit_misc(out: &mut Sink) {
    for id in 0..=u8::MAX {
        let Some(d) = crate::devfs::info(id as u16) else { continue };
        if d.major != 10 || !crate::devfs::visible(id as u16) {
            continue;
        }
        out.line(format_args!("{:>3} {}\n", d.minor, d.name));
    }
}

/// `/proc/swaps`: one row per live swap area.  Sizes and usage are in 1 KiB
/// units, as in Linux; the row is generated from the live area state.
fn emit_swaps(out: &mut Sink) {
    out.put(b"Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n");
    for info in crate::swap::info_snapshot().iter() {
        let path = info.path_bytes();
        if path.is_empty() {
            continue;
        }
        out.put(path);
        out.put(b"\tfile\t\t");
        out.line(format_args!(
            "{}\t\t{}\t\t{}\n",
            info.total_bytes / 1024,
            info.used_bytes / 1024,
            info.priority
        ));
    }
}

/// `/proc/vmstat`: only counters the kernel actually maintains are emitted.
/// Fields that describe an absent subsystem (swap, slab reclaim, THP) are
/// omitted rather than printed as fabricated zeros.
fn emit_vmstat(out: &mut Sink) {
    let s = crate::pmm::stats();
    let pc = crate::vfs::pagecache_stats();
    let (mut minf, mut majf) = (0u64, 0u64);
    unsafe {
        for i in 0..sched::MAX_TASKS as u32 {
            if let Some(t) = sched::task_mut(i) {
                if (*t).used != 0 {
                    minf = minf.saturating_add((*t).min_flt);
                    majf = majf.saturating_add((*t).maj_flt);
                }
            }
        }
    }
    let mut sectors_read = 0u64;
    let mut sectors_written = 0u64;
    for di in 0..crate::block::device_count() {
        if let Some(io) = crate::block::io_stats(di) {
            sectors_read = sectors_read.saturating_add(io.sectors_read);
            sectors_written = sectors_written.saturating_add(io.sectors_written);
        }
    }
    out.line(format_args!("nr_free_pages {}\n", s.free / crate::pmm::PAGE));
    out.line(format_args!("nr_alloc_batch {}\n", s.cached / crate::pmm::PAGE));
    out.line(format_args!("nr_file_pages {}\n", pc.resident_pages));
    out.line(format_args!("nr_dirty {}\n", pc.dirty_pages));
    // Linux's `pgpgin`/`pgpgout` are in 1 KiB units, not sectors: the block
    // counters are logical sectors, so convert through the byte count.
    out.line(format_args!(
        "pgpgin {}\n",
        sectors_read.saturating_mul(512) / 1024
    ));
    out.line(format_args!(
        "pgpgout {}\n",
        sectors_written.saturating_mul(512) / 1024
    ));
    out.line(format_args!("pgfault {}\n", minf.saturating_add(majf)));
    out.line(format_args!("pgmajfault {}\n", majf));
    let (pswpin, pswpout) = crate::swap::stats();
    out.line(format_args!("pswpin {}\n", pswpin));
    out.line(format_args!("pswpout {}\n", pswpout));
    // Resident kernel-stack pages.  Every live task owns a 64 KiB slot
    // (one guard page + 15 usable pages), so the count is
    // `tasks * 15`; it is a real allocation count, not a guess.
    let tasks = sched::task_count() as u64;
    out.line(format_args!(
        "nr_kernel_stack {}\n",
        tasks.saturating_mul(15)
    ));
    // Page-table pages are per-address-space and this kernel does not keep a
    // global reverse count, so a system-wide `nr_page_table_pages` would be
    // invented; it is omitted rather than fabricated.
}

/// `/proc/modules`: one line per loaded module in Linux's
/// `name size refcount deps state address` layout.
fn emit_modules(out: &mut Sink) {
    for slot in 0..crate::module::MAX_MODULES {
        let Some(m) = crate::module::snapshot(slot) else {
            continue;
        };
        out.put(&m.name[..m.name_len]);
        out.line(format_args!(
            " {} {} - {} {:#018x}\n",
            m.total,
            m.refs,
            crate::module::state_name(m.state),
            m.base
        ));
    }
}

/// TCP sockets split by address family, plus the TIME_WAIT and orphan rows
/// `/proc/net/sockstat` reports for IPv4.
fn tcp_socket_counts() -> (u64, u64, u64, u64, u64) {
    // Linux's TCP_TIME_WAIT is 7 and `/proc/net/tcp` prints the same code;
    // `net.rs` keeps its own copy private, so name the wire value here.
    const TCP_TIME_WAIT: u8 = 7;
    const BATCH: usize = 16;
    let mut rows = [crate::net::TcpSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    let (mut v4, mut v6, mut tw, mut orphan, mut total) = (0u64, 0u64, 0u64, 0u64, 0u64);
    loop {
        let (n, next) = crate::net::tcp_sock_snapshot_from(start, &mut rows);
        for r in rows[..n].iter() {
            total += 1;
            if r.family == crate::net::AF_INET6 {
                v6 += 1;
            } else {
                v4 += 1;
                if r.state == TCP_TIME_WAIT {
                    tw += 1;
                }
                if r.orphan {
                    orphan += 1;
                }
            }
        }
        if next >= 1024 || n == 0 {
            break;
        }
        start = next;
    }
    (v4, v6, tw, orphan, total)
}

/// UDP sockets split by address family.
fn udp_socket_counts() -> (u64, u64) {
    const BATCH: usize = 16;
    let mut rows = [crate::net::UdpSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    let (mut v4, mut v6) = (0u64, 0u64);
    loop {
        let (n, next) = crate::net::udp_sock_snapshot_from(start, &mut rows);
        for r in rows[..n].iter() {
            if r.family == crate::net::AF_INET6 {
                v6 += 1;
            } else {
                v4 += 1;
            }
        }
        if n == 0 {
            break;
        }
        start = next;
    }
    (v4, v6)
}

fn tcp_socket_count() -> u64 {
    tcp_socket_counts().4
}

fn udp_socket_count() -> u64 {
    let (v4, v6) = udp_socket_counts();
    v4 + v6
}

fn unix_socket_count() -> u64 {
    const BATCH: usize = 16;
    let mut rows = [crate::unix_socket::UnixSockInfo::zeroed(); BATCH];
    let mut start = 0usize;
    let mut n_total = 0u64;
    loop {
        let (n, next) = crate::unix_socket::unix_sock_snapshot_from(start, &mut rows);
        n_total += n as u64;
        if n == 0 || next >= crate::unix_socket::MAX_ENDPOINTS {
            break;
        }
        start = next;
    }
    n_total
}

/// `/proc/net/protocols`: per-protocol socket counts.  The size/memory/press
/// columns are not tracked by this stack, so they are honestly zero.
fn emit_net_protocols(out: &mut Sink) {
    out.put(b"protocol  size sockets  memory press maxhdr  slab inuse\n");
    out.line(format_args!("TCP 0 {} 0 0 0 0 0\n", tcp_socket_count()));
    out.line(format_args!("UDP 0 {} 0 0 0 0 0\n", udp_socket_count()));
    out.line(format_args!("UNIX 0 {} 0 0 0 0 0\n", unix_socket_count()));
}

/// `/proc/net/sockstat` and `sockstat6`: the live socket-population summary
/// read by `ss -s`, `netstat -s` and monitoring agents.  Counts come from the
/// same socket snapshots that back `/proc/net/{tcp,udp,unix}`, so the files
/// cannot disagree.  `mem` and the fragment rows are zero because this stack
/// keeps no socket-memory or IP-fragment accounting; `orphan`/`tw` are the
/// real IPv4 socket states, not constants.
fn emit_sockstat(out: &mut Sink, v6: bool) {
    let (tcp4, tcp6, tw, orphan, _tcp_total) = tcp_socket_counts();
    let (udp4, udp6) = udp_socket_counts();
    let unix = unix_socket_count();
    if v6 {
        out.line(format_args!("TCP6: inuse {}\n", tcp6));
        out.line(format_args!("UDP6: inuse {}\n", udp6));
        out.put(b"UDPLIT6: inuse 0\n");
        out.put(b"RAW6: inuse 0\n");
        out.put(b"FRAG6: inuse 0 memory 0\n");
    } else {
        out.line(format_args!("sockets: used {}\n", tcp4 + tcp6 + udp4 + udp6 + unix));
        out.line(format_args!(
            "TCP: inuse {} orphan {} tw {} alloc {} mem 0\n",
            tcp4, orphan, tw, tcp4
        ));
        out.line(format_args!("UDP: inuse {} mem 0\n", udp4));
        out.put(b"UDPLITE: inuse 0\n");
        out.put(b"RAW: inuse 0\n");
        out.put(b"FRAG: inuse 0 memory 0\n");
        out.line(format_args!("UNIX: inuse {}\n", unix));
    }
}

fn emit_net_empty(out: &mut Sink, header: &[u8]) {
    out.put(header);
}

/// `/proc/net/snmp`: Linux's `Ip:`/`Icmp:`/`IcmpMsg:`/`Tcp:`/`Udp:` counter
/// tables.  A monitoring agent (`netstat -s`, node_exporter, `ss -s`) reads
/// the two header lines then one value line per protocol, so the row order
/// and names must match exactly.
///
/// Every reported value comes from a live counter.  Traffic totals are the
/// per-interface packet counters; the socket population rows come from the
/// same snapshots `/proc/net/{tcp,udp}` use, so the two files cannot
/// disagree; ICMP receive/echo-reply/drop counts come from the ICMP handler;
/// IPv4 fragment counters come from the fragmenter.  A row whose counters
/// this stack does not keep is reported with the value that is really known
/// (zero only where zero is the true state).
fn emit_net_snmp(out: &mut Sink) {
    // Aggregate receive/transmit packet counts across physical interfaces.
    // Loopback frames never reach the IP layer, so the NIC row is the IP
    // total.
    let mut rx_packets = 0u64;
    let mut tx_packets = 0u64;
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for f in rows[..n].iter() {
        rx_packets = rx_packets.saturating_add(f.rx_packets);
        tx_packets = tx_packets.saturating_add(f.tx_packets);
    }
    let frag = crate::net::frag_stats();
    let (tcp4, _tcp6, _tw, _orphan, _total) = tcp_socket_counts();
    let (_udp4, _udp6) = udp_socket_counts();
    let icmp = crate::net::icmp_counters();
    let in_receives = rx_packets.saturating_add(frag.rx_fragments);
    out.put(b"Ip: Forwarding DefaultTTL InReceives InHdrErrors InAddrErrors ForwDatagrams InUnknownProtos InDiscards InDelivers OutRequests OutDiscards OutNoRoutes ReasmTimeout ReasmReqds ReasmOKs ReasmFails FragOKs FragFails FragCreates\n");
    out.line(format_args!(
        "Ip: 0 64 {} 0 0 0 0 0 {} {} 0 0 0 {} {} 0 {} {} {}\n",
        in_receives, in_receives, tx_packets, frag.rx_fragments, frag.reasm_ok,
        frag.tx_fragments, frag.tx_drops, frag.tx_datagrams,
    ));
    out.put(b"Icmp: InMsgs InErrors InCsumErrors InDestUnreachs InTimeExcds InParmProbs InSrcQuenchs InRedirects InEchos InEchoReps InTimestamps InTimestampReps InAddrMasks InAddrMaskReps OutMsgs OutErrors OutDestUnreachs OutTimeExcds OutParmProbs OutSrcQuenchs OutRedirects OutEchos OutEchoReps OutTimestamps OutTimestampReps OutAddrMasks OutAddrMaskReps\n");
    // `InEchos` are the echo requests this stack answered; `InEchoReps` are
    // the replies it received (ping).  No ICMP error-message generator
    // exists, so the error columns are the real zero.
    out.line(format_args!(
        "Icmp: {} {} 0 0 0 0 0 0 {} {} 0 0 0 0 {} 0 0 0 0 0 0 {} {} 0 0 0 0\n",
        icmp.in_echos, icmp.drops, icmp.in_echos, icmp.in_echo_reps,
        icmp.out_msgs, icmp.in_echos, icmp.out_echo_reps,
    ));
    out.put(b"IcmpMsg: InType0 InType3 InType8 InType11 OutType0 OutType3 OutType8 OutType11\n");
    out.line(format_args!(
        "IcmpMsg: {} 0 {} 0 {} 0 {} 0\n",
        icmp.in_echo_reps, icmp.in_echos, icmp.out_echo_reps, icmp.in_echos,
    ));
    out.put(b"Tcp: RtoAlgorithm RtoMin RtoMax MaxConn ActiveOpens PassiveOpens AttemptFails EstabResets CurrEstab InSegs OutSegs RetransSegs InErrs OutRsts InCsumErrors\n");
    // RTO bounds are the RFC 6298 values `net.rs` clamps to, MaxConn is the
    // socket table size, and `CurrEstab` is the live IPv4 TCP population.
    // There is no segment-accounting counter, so those columns are the real
    // zero.
    out.line(format_args!(
        "Tcp: 1 200 120000 -1 0 0 0 0 {} 0 0 0 0 0 0\n",
        tcp4,
    ));
    out.put(b"Udp: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors IgnoredMulti\n");
    out.put(b"Udp: 0 0 0 0 0 0 0 0\n");
    out.put(b"UdpLite: InDatagrams NoPorts InErrors OutDatagrams RcvbufErrors SndbufErrors InCsumErrors IgnoredMulti\n");
    out.put(b"UdpLite: 0 0 0 0 0 0 0 0\n");
}

/// `/proc/net/snmp6`: the IPv6 counter table.  Every row is a live `net.rs`
/// counter; a counter this stack does not maintain is absent rather than
/// reported as a made-up zero.
fn emit_net_snmp6(out: &mut Sink) {
    let (rx, tx, drops, icmp6_req) = crate::net::ipv6_counters();
    out.line(format_args!("Ip6InReceives                    {}\n", rx));
    out.line(format_args!("Ip6OutRequests                   {}\n", tx));
    out.line(format_args!("Ip6InHdrErrors                   {}\n", drops));
    out.line(format_args!("Ip6InDiscards                    {}\n", drops));
    out.line(format_args!(
        "Ip6InDelivers                    {}\n",
        rx.saturating_sub(drops)
    ));
    out.line(format_args!("Ip6OutDiscards                   0\n"));
    out.line(format_args!("Icmp6InMsgs                      {}\n", icmp6_req));
    out.line(format_args!("Icmp6OutMsgs                     {}\n", icmp6_req));
    out.line(format_args!("Icmp6InEchos                     {}\n", icmp6_req));
    out.line(format_args!("Icmp6OutEchoReps                 {}\n", icmp6_req));
}

/// `/proc/<pid>/auxv`: the initial vector `build_stack` installed, copied from
/// the target's stack.  Linux stores the same 16-byte `(AT_*, value)` pairs
/// (including the final `AT_NULL`) in `mm->saved_auxv`; reading the live stack
/// copy is equivalent and avoids a second per-exec allocation.
unsafe fn emit_auxv(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ESRCH);
    }
    let pairs = (*t).auxv_pairs as usize;
    let addr = (*t).auxv_addr;
    if pairs == 0 || addr == 0 || (*t).abi != 1 {
        // A native task never received an auxv vector; Linux would not have a
        // /proc entry for it in the first place, so ENOENT is the honest
        // answer rather than an empty file.
        return Err(ENOENT);
    }
    let len = pairs
        .checked_mul(16)
        .filter(|n| *n <= 512)
        .ok_or(EIO)?;
    let mut buf = [0u8; 512];
    crate::linux::copy_from_user((*t).pml4, addr, &mut buf[..len]).map_err(|_| EIO)?;
    out.put(&buf[..len]);
    Ok(())
}

unsafe fn emit_personality(e: Entry, out: &mut Sink) -> Result<(), i64> {
    if task_ptr(e.pid).is_null() {
        return Err(ESRCH);
    }
    // Linux prints the raw `personality` word as eight lowercase hex digits.
    out.line(format_args!("{:08x}\n", crate::linux::proc_personality(e.pid)));
    Ok(())
}

unsafe fn emit_oom_score_adj(e: Entry, out: &mut Sink) -> Result<(), i64> {
    if task_ptr(e.pid).is_null() {
        return Err(ESRCH);
    }
    out.line(format_args!("{}\n", crate::linux::proc_oom_score_adj(e.pid)));
    Ok(())
}

unsafe fn generate(e: Entry, out: &mut Sink) -> Result<(), i64> {
    // Linux pins a proc inode's task_struct for the file's lifetime and
    // returns ESRCH once the task is gone; the slot-reuse case is filtered by
    // the open description's generation check in `read_proc_open`.
    if e.pid != 0 && is_regular(e) && task_ptr(e.pid).is_null() {
        return Err(ESRCH);
    }
    match e.kind {
        K_ROOT_DIR | K_PID_DIR | K_TASK_DIR | K_NS_DIR | K_FD_DIR | K_FDINFO_DIR
        | K_SYS_NET_DIR => Err(EISDIR),
        K_COMM => emit_comm(e, out),
        K_AUXV => emit_auxv(e, out),
        K_PERSONALITY => emit_personality(e, out),
        K_OOM_SCORE_ADJ => emit_oom_score_adj(e, out),
        K_CHILDREN => emit_children(e, out),
        K_SCHED => emit_sched(e, out),
        K_SCHEDSTAT => emit_schedstat(e, out),
        K_CPUSET => {
            emit_online_cpus(out);
            Ok(())
        }
        K_STACK => emit_stack(e, out),
        K_FDINFO => emit_fdinfo(e, out),
        K_SMAPS => emit_smaps(e, out),
        K_CGROUP => Ok(()),
        K_MODULES => {
            emit_modules(out);
            Ok(())
        }
        K_DEVICES => {
            emit_devices(out);
            Ok(())
        }
        K_MISC => {
            emit_misc(out);
            Ok(())
        }
        K_SWAPS => {
            emit_swaps(out);
            Ok(())
        }
        K_VMSTAT => {
            emit_vmstat(out);
            Ok(())
        }
        K_NET_PROTOCOLS => {
            emit_net_protocols(out);
            Ok(())
        }
        K_NET_SNMP => {
            emit_net_snmp(out);
            Ok(())
        }
        K_NET_SNMP6 => {
            emit_net_snmp6(out);
            Ok(())
        }
        K_SOCKSTAT => {
            emit_sockstat(out, false);
            Ok(())
        }
        K_SOCKSTAT6 => {
            emit_sockstat(out, true);
            Ok(())
        }
        K_NET_NETLINK => {
            emit_net_empty(
                out,
                b"sk       Eth Pid    Groups   Rmem     Wmem     Dump     Locks     Drops     Inode\n",
            );
            Ok(())
        }
        K_NET_PACKET => {
            emit_net_empty(out, b"sk       RefCnt Type Proto  Iface R Rmem   User   Inode\n");
            Ok(())
        }
        K_NET_RAW => {
            emit_net_empty(
                out,
                b"  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n",
            );
            Ok(())
        }
        K_NET_IGMP => {
            emit_net_empty(
                out,
                b"Idx\tDevice    : Count Querier\tGroup    Users Timer\tReporter\n",
            );
            Ok(())
        }
        K_SYS_KERNEL_RANDOM_UUID => {
            let mut b = [0u8; 16];
            crate::random::fill(&mut b);
            b[6] = (b[6] & 0x0f) | 0x40;
            b[8] = (b[8] & 0x3f) | 0x80;
            out.line(format_args!(
                "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}\n",
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
            ));
            Ok(())
        }
        K_SYS_KERNEL_RANDOM_ENTROPY => {
            // There is no entropy accounting in the ChaCha20 CSPRNG; 0 is the
            // honest value, and Linux tools that only display it still work.
            out.put(b"0\n");
            Ok(())
        }
        K_STATUS => emit_status(e, out),
        K_STAT => emit_stat(e, out),
        K_STATM => emit_statm(e, out),
        K_IO => emit_io(e, out),
        K_WCHAN => emit_wchan(e, out),
        K_SMAPS_ROLLUP => emit_smaps_rollup(e, out),
        K_CMDLINE => emit_cmdline(e, out),
        K_ENVIRON => emit_environ(e, out),
        K_MAPS => emit_maps(e, out),
        K_LIMITS => emit_limits(e, out),
        K_MEMINFO => {
            emit_meminfo(out);
            Ok(())
        }
        K_CPUINFO => {
            emit_cpuinfo(out);
            Ok(())
        }
        K_VERSION => {
            emit_version(out);
            Ok(())
        }
        K_UPTIME => {
            emit_uptime(out);
            Ok(())
        }
        K_LOADAVG => {
            emit_loadavg(out);
            Ok(())
        }
        K_MOUNTS => {
            emit_mounts(out);
            Ok(())
        }
        K_MOUNTINFO => {
            emit_mountinfo(out);
            Ok(())
        }
        K_FILESYSTEMS => {
            emit_filesystems(out);
            Ok(())
        }
        K_PROC_STAT => {
            emit_proc_stat(out);
            Ok(())
        }
        K_INTERRUPTS => {
            emit_interrupts(out);
            Ok(())
        }
        K_SOFTIRQS => {
            emit_softirqs(out);
            Ok(())
        }
        K_PAGECACHE => {
            emit_pagecache(out);
            Ok(())
        }
        K_FFS2STAT => {
            emit_ffs2stat(out);
            Ok(())
        }
        K_FD_DIR => Err(EISDIR),
        K_NET_DIR => Err(EISDIR),
        K_NET_DEV => {
            emit_net_dev(out);
            Ok(())
        }
        K_NET_IF_INET6 => {
            emit_net_if_inet6(out);
            Ok(())
        }
        K_NET_TCP => {
            emit_net_tcp(out, false);
            Ok(())
        }
        K_NET_TCP6 => {
            emit_net_tcp(out, true);
            Ok(())
        }
        K_NET_UDP => {
            emit_net_udp(out, false);
            Ok(())
        }
        K_NET_UDP6 => {
            emit_net_udp(out, true);
            Ok(())
        }
        K_NET_UNIX => {
            emit_net_unix(out);
            Ok(())
        }
        K_DISKSTATS => {
            emit_diskstats(out);
            Ok(())
        }
        K_PARTITIONS => {
            emit_partitions(out);
            Ok(())
        }
        // Read-only `/proc/sys`.  Each value is the live kernel figure, not a
        // fixed string: `pid_max`/`threads-max` come from the task table,
        // `file-max` from the descriptor hard limit, and `hostname` from the
        // initial UTS namespace, so a tool that reads them sees this kernel.
        K_SYS_KERNEL_HOSTNAME => {
            let mut name = [0u8; 65];
            let n = crate::linux::initial_hostname(&mut name);
            out.put(&name[..n]);
            out.put(b"\n");
            Ok(())
        }
        K_SYS_KERNEL_OSTYPE => {
            out.put(b"Linux\n");
            Ok(())
        }
        K_SYS_KERNEL_OSRELEASE => {
            out.put(crate::KERNEL_RELEASE.as_bytes());
            out.put(b"\n");
            Ok(())
        }
        K_SYS_KERNEL_VERSION => {
            out.put(b"#1 SMP PREEMPT FerrumOS\n");
            Ok(())
        }
        K_SYS_KERNEL_PID_MAX => {
            // Linux's default is 32768; this kernel allocates PIDs from the
            // fixed task table, so the honest value is that table's size.
            out.line(format_args!("{}\n", sched::MAX_TASKS));
            Ok(())
        }
        K_SYS_KERNEL_THREADS_MAX => {
            out.line(format_args!("{}\n", sched::MAX_TASKS));
            Ok(())
        }
        K_SYS_KERNEL_CAP_LAST_CAP => {
            // The highest capability this kernel's table implements.  `capget`
            // rejects numbers above it with EINVAL, so this is the live bound,
            // not Linux's historical 40 copied from a header.
            out.line(format_args!("{}\n", crate::linux_abi::caps::CAP_LAST_CAP));
            Ok(())
        }
        K_SYS_KERNEL_RANDOM_BOOT_ID => {
            // A boot id must be stable for the life of the boot and differ
            // across boots.  Derive it from the kernel image address, the
            // usable-RAM total and the RTC boot time, all of which are fixed
            // for this boot; there is no persistent random seed to hash.
            let st = crate::pmm::stats();
            let t = crate::rtc::unix_ms();
            let mut x = 0x9E37_79B9_7F4A_7C15u64
                ^ st.total.rotate_left(17)
                ^ (t as u64).rotate_left(41);
            // SplitMix64 finalizer: cheap, deterministic and well distributed.
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            let hi = x;
            let lo = x
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(29)
                ^ (t as u64);
            out.line(format_args!(
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}\n",
                (hi >> 32) as u32,
                (hi >> 16) as u16,
                (hi & 0xffff) as u16,
                ((lo >> 48) & 0x0fff) as u16 | 0x4000,
                lo & 0xffff_ffff_ffff,
            ));
            Ok(())
        }
        K_SYS_VM_OVERCOMMIT => {
            // 0 = heuristic overcommit, which is what this kernel does: a
            // mapping succeeds and pages are allocated on fault.
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_FS_FILE_MAX => {
            out.line(format_args!("{}\n", fdtable::FD_HARD_MAX));
            Ok(())
        }
        K_SYS_KERNEL_DOMAINNAME => {
            let mut name = [0u8; 65];
            let n = crate::linux::initial_domainname(&mut name);
            out.put(&name[..n]);
            out.put(b"\n");
            Ok(())
        }
        // SysV IPC / POSIX queue ceilings, read from the modules that
        // enforce them.
        K_SYS_KERNEL_SHMMAX => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().shmmax));
            Ok(())
        }
        K_SYS_KERNEL_SHMMNI => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().shmmni));
            Ok(())
        }
        K_SYS_KERNEL_MSGMAX => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().msgmax));
            Ok(())
        }
        K_SYS_KERNEL_MSGMNB => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().msgmnb));
            Ok(())
        }
        K_SYS_KERNEL_MSGMNI => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().msgmni));
            Ok(())
        }
        K_SYS_KERNEL_SEM => {
            let l = crate::linux::sysv_ipc::limits();
            // Linux's `sem` row is `semmsl semmns semopm semmni`.
            out.line(format_args!(
                "{} {} {} {}\n", l.semmsl, l.semmns, l.semopm, l.semmni
            ));
            Ok(())
        }
        K_SYS_KERNEL_SEMMNI => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().semmni));
            Ok(())
        }
        K_SYS_KERNEL_SEMMSL => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().semmsl));
            Ok(())
        }
        K_SYS_KERNEL_SEMOPM => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().semopm));
            Ok(())
        }
        K_SYS_KERNEL_SEMMNS => {
            out.line(format_args!("{}\n", crate::linux::sysv_ipc::limits().semmns));
            Ok(())
        }
        // Scheduling policy knobs: 0 is the real state.  This scheduler does
        // not run the child first and has no autogroup or NUMA balancing.
        K_SYS_KERNEL_SCHED_CHILD_RUNS_FIRST
        | K_SYS_KERNEL_SCHED_AUTOGROUP
        | K_SYS_KERNEL_NUMA_BALANCING
        | K_SYS_KERNEL_PANIC
        | K_SYS_KERNEL_PANIC_ON_OOPS
        | K_SYS_KERNEL_PRINT_FATAL_SIGNALS
        | K_SYS_KERNEL_DMESG_RESTRICT => {
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_KERNEL_RANDOMIZE_VA_SPACE => {
            out.line(format_args!(
                "{}\n",
                crate::linux::randomize_va_space()
            ));
            Ok(())
        }
        K_SYS_FS_FILE_NR => {
            // `nr_files nr_free_files max_files`.  Only thread-group leaders
            // own a descriptor table (CLONE_FILES threads share it), so this
            // sums each table once.  `nr_free` has no meaning for a sparse
            // table and is reported as 0.
            let mut open = 0u64;
            unsafe {
                for i in 0..sched::MAX_TASKS as u32 {
                    let Some(t) = sched::task_mut(i) else { continue };
                    if (*t).used == 0 || (*t).tgid != i {
                        continue;
                    }
                    let table = sched::peek_fdtable(t);
                    if !table.is_null() {
                        let (_, _, used, _) = fdtable::limits(table);
                        open = open.saturating_add(used as u64);
                    }
                }
            }
            out.line(format_args!("{} 0 {}\n", open, fdtable::FD_HARD_MAX));
            Ok(())
        }
        K_SYS_FS_INODE_NR => {
            // `nr_inodes nr_free_inodes`.  The VFS node table has no unused
            // pool; every allocated node is live, so the second figure is 0.
            out.line(format_args!("{} 0\n", crate::vfs::count_nodes()));
            Ok(())
        }
        K_SYS_FS_INODE_MAX => {
            out.line(format_args!("{}\n", crate::vfs::MAX_NODES));
            Ok(())
        }
        K_SYS_FS_NR_OPEN => {
            out.line(format_args!("{}\n", fdtable::FD_HARD_MAX));
            Ok(())
        }
        K_SYS_FS_OVERFLOWUID | K_SYS_FS_OVERFLOWGID => {
            // Linux's `overflowuid`/`overflowgid` default.
            out.line(format_args!("{}\n", 65534));
            Ok(())
        }
        K_SYS_FS_INOTIFY_WATCHES => {
            out.line(format_args!("{}\n", crate::inotify::max_watches()));
            Ok(())
        }
        K_SYS_FS_INOTIFY_INSTANCES => {
            out.line(format_args!("{}\n", crate::inotify::max_instances()));
            Ok(())
        }
        K_SYS_FS_INOTIFY_QUEUED => {
            out.line(format_args!("{}\n", crate::inotify::event_ring()));
            Ok(())
        }
        K_SYS_FS_MQUEUE_MSG_MAX => {
            out.line(format_args!("{}\n", crate::linux::mqueue::limits().1));
            Ok(())
        }
        K_SYS_FS_MQUEUE_MSGSIZE_MAX => {
            out.line(format_args!("{}\n", crate::linux::mqueue::limits().2));
            Ok(())
        }
        K_SYS_FS_MQUEUE_QUEUES_MAX => {
            out.line(format_args!("{}\n", crate::linux::mqueue::limits().0));
            Ok(())
        }
        K_SYS_VM_MAX_MAP_COUNT => {
            out.line(format_args!("{}\n", crate::linux::proc_max_map_count()));
            Ok(())
        }
        K_SYS_VM_MMAP_MIN_ADDR => {
            // `mmap` accepts a low address when it is free; there is no
            // mmap_min_addr policy, so the enforced minimum is 0.
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_VM_MIN_FREE_KBYTES => {
            // The PMM has no reserved free-watermark.
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_VM_NR_HUGEPAGES => {
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_NET_CORE_SOMAXCONN => {
            out.line(format_args!("{}\n", crate::net::max_backlog()));
            Ok(())
        }
        K_SYS_NET_IPV4_PORT_RANGE => {
            let (lo, hi) = crate::net::ephemeral_port_range();
            out.line(format_args!("{} {}\n", lo, hi));
            Ok(())
        }
        K_SYS_NET_IPV4_FORWARD | K_SYS_NET_IPV4_SYNCOOKIES
        | K_SYS_NET_IPV6_DISABLE | K_SYS_NET_IPV6_FORWARDING => {
            // No IPv4 forwarding, no SYN-cookie generator, and IPv6 is
            // enabled with no forwarding.
            out.put(b"0\n");
            Ok(())
        }
        K_SYS_NET_IPV4_DEFAULT_TTL => {
            out.line(format_args!("{}\n", 64));
            Ok(())
        }
        K_SYS_NET_IPV4_FIN_TIMEOUT => {
            out.line(format_args!("{}\n", crate::net::tcp_fin_timeout_secs()));
            Ok(())
        }
        K_SYS_DIR | K_SYS_KERNEL_DIR | K_SYS_KERNEL_RANDOM_DIR | K_SYS_VM_DIR
        | K_SYS_FS_DIR | K_SYS_FS_INOTIFY_DIR | K_SYS_FS_MQUEUE_DIR
        | K_SYS_NET_CORE_DIR | K_SYS_NET_IPV4_DIR | K_SYS_NET_IPV6_DIR
        | K_SYS_NET_IPV6_CONF_DIR | K_SYS_NET_IPV6_ALL_DIR => Err(EISDIR),
        K_NET_ROUTE => {
            emit_net_route(out);
            Ok(())
        }
        K_NET_ARP => {
            emit_net_arp(out);
            Ok(())
        }
        _ => Err(EINVAL),
    }
}

/// Generate at most `out.len()` bytes of `e` starting at `offset`.  A read at
/// or beyond the generated end returns 0.  Negative/overflowing offsets are
/// rejected; no path allocates.
pub fn read(e: Entry, offset: u64, out: &mut [u8]) -> Result<usize, i64> {
    if offset > i64::MAX as u64 {
        return Err(EINVAL);
    }
    if out.is_empty() {
        return Ok(0);
    }
    // Preserve the entry argument: `/proc/<pid>/fdinfo/N` needs N, and
    // `Entry::new` only carries kind/pid.  Dropping it here made every
    // fdinfo read fall back to descriptor 0.
    let entry = Entry {
        kind: e.kind,
        pid: e.pid,
        arg: e.arg,
    };
    let mut sink = Sink::new(out, offset);
    unsafe { generate(entry, &mut sink)? };
    Ok(sink.written())
}

/// Write one of the writable proc files this layer publishes.
///
/// `/proc/<pid>/comm`, `/proc/<pid>/oom_score_adj` and the UTS
/// `/proc/sys/kernel/{hostname,domainname}` leaves are the writable surface.
/// The sysctl handlers strip the trailing newline `echo`/`sysctl` add, reject
/// an embedded NUL and more than `UTS_LEN` bytes, then update the calling
/// task's UTS namespace through the same function `sethostname(2)` uses, so
/// `uname(2)` and the next read observe the change.  Every other proc file is
/// refused at `open(2)` (EACCES), not silently accepted.
pub fn write(e: Entry, _offset: u64, data: &[u8]) -> Result<usize, i64> {
    match e.kind {
        K_COMM => {
            let r = unsafe { crate::linux::proc_write_comm(e.pid, data) };
            if r < 0 {
                Err(r)
            } else {
                Ok(r as usize)
            }
        }
        K_OOM_SCORE_ADJ => {
            let text = core::str::from_utf8(data).map_err(|_| EINVAL)?;
            let value = parse_int(text.trim())?;
            let r = unsafe { crate::linux::proc_write_oom_score_adj(e.pid, value) };
            if r < 0 {
                Err(r)
            } else {
                Ok(data.len())
            }
        }
        K_SYS_KERNEL_HOSTNAME | K_SYS_KERNEL_DOMAINNAME => {
            // Linux's `proc_doutsstring` trims the trailing line ending a
            // shell write adds; other whitespace is part of the name.
            let mut end = data.len();
            while end > 0 && (data[end - 1] == b'\n' || data[end - 1] == b'\r') {
                end -= 1;
            }
            let value = &data[..end];
            if value.len() > 64 || value.contains(&0) {
                return Err(EINVAL);
            }
            let domain = e.kind == K_SYS_KERNEL_DOMAINNAME;
            let r = crate::linux::proc_write_uts_name(value, domain);
            if r < 0 {
                Err(r)
            } else {
                Ok(data.len())
            }
        }
        K_SYS_KERNEL_RANDOMIZE_VA_SPACE => {
            // Only the ASLR levels the exec path implements are accepted.  A
            // write of 1 enables stack/mmap/PIE/loader randomization; 2 is
            // refused because this kernel does not randomize brk and must not
            // claim a mitigation it does not apply.
            if data.len() > 32 || data.contains(&0) {
                return Err(EINVAL);
            }
            let text = core::str::from_utf8(data).map_err(|_| EINVAL)?;
            let value = parse_int(text.trim())?;
            if !(0..=1).contains(&value) {
                return Err(EINVAL);
            }
            crate::linux::set_randomize_va_space(value as u32)
                .map_err(|e| e as i64)?;
            Ok(data.len())
        }
        _ => Err(EACCES),
    }
}

/// True when a write of `len` bytes to `e` is larger than the syscall's
/// bounded staging buffer and must be rejected before it is truncated.  The
/// UTS handlers then apply their own `UTS_LEN` limit after stripping the
/// trailing newline, so a legal 64-byte name plus `\n` is accepted while a
/// 65-byte name is EINVAL.  The two per-task text files retain their existing
/// truncation/parse behaviour.
pub fn oversize_write(e: Entry, len: usize) -> bool {
    len > 256
        && matches!(
            e.kind,
            K_SYS_KERNEL_HOSTNAME | K_SYS_KERNEL_DOMAINNAME
        )
}

/// `kstrtoint(..., 0, ...)`-style decimal/hex parse for a trimmed token.
fn parse_int(text: &str) -> Result<i32, i64> {
    let (neg, body) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if body.is_empty() {
        return Err(EINVAL);
    }
    let (radix, digits) = if let Some(rest) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        (16u32, rest)
    } else {
        (10u32, body)
    };
    if digits.is_empty() {
        return Err(EINVAL);
    }
    let mut v: i64 = 0;
    for &b in digits.as_bytes() {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as i64,
            b'a'..=b'f' => (b - b'a' + 10) as i64,
            b'A'..=b'F' => (b - b'A' + 10) as i64,
            _ => return Err(EINVAL),
        };
        if d >= radix as i64 {
            return Err(EINVAL);
        }
        v = v.saturating_mul(radix as i64).saturating_add(d);
    }
    if neg {
        v = -v;
    }
    if v < i32::MIN as i64 || v > i32::MAX as i64 {
        return Err(EINVAL);
    }
    Ok(v as i32)
}

/// Bounded `getdents64` generation.  Only `/proc/self/fd` is a directory in
/// this layer; entries are `.`/`..` followed by live descriptors in numeric
/// order.  Returns `(bytes_written, next_cookie)`.
pub fn getdents(e: Entry, start: u64, out: &mut [u8]) -> Result<(usize, u64), i64> {
    if !is_dir(e) {
        return Err(-20); // ENOTDIR
    }
    let mut idx = 0u64;
    let mut used = 0usize;
    macro_rules! emit {
        ($name:expr, $ino:expr, $dtype:expr) => {{
            if idx >= start {
                let name: &[u8] = $name;
                let reclen = (19 + name.len() + 1 + 7) & !7;
                if used + reclen > out.len() {
                    break;
                }
                out[used..used + 8].copy_from_slice(&($ino as u64).to_le_bytes());
                out[used + 8..used + 16]
                    .copy_from_slice(&((idx + 1) as i64).to_le_bytes());
                out[used + 16..used + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
                out[used + 18] = $dtype;
                out[used + 19..used + 19 + name.len()].copy_from_slice(name);
                out[used + 19 + name.len()] = 0;
                used += reclen;
            }
            idx += 1;
        }};
    }

    // The macro's `break` exits whichever loop is innermost.  The outer
    // `loop` gives the first two emits a legal break target when the caller's
    // buffer cannot hold even `.`/`..`; the fd loop has its own.
    loop {
        emit!(b".", stable_ino(e), 4u8);
        emit!(b"..", 0x5052_4f43_0000_0000u64, 4u8);
        // The top-level /proc directory lists the live thread-group leaders and
    // the two magic self entries, followed by every implemented system file.
    if e.kind == K_ROOT_DIR {
        emit!(b"self", stable_ino(Entry::new(K_PID_DIR, self_pid())), 10u8);
        emit!(b"thread-self", stable_ino(Entry::new(K_PID_DIR, sched::current_tid())), 10u8);
        for (name, kind) in [
            (&b"cpuinfo"[..], K_CPUINFO),
            (&b"devices"[..], K_DEVICES),
            (&b"diskstats"[..], K_DISKSTATS),
            (&b"filesystems"[..], K_FILESYSTEMS),
            (&b"interrupts"[..], K_INTERRUPTS),
            (&b"loadavg"[..], K_LOADAVG),
            (&b"meminfo"[..], K_MEMINFO),
            (&b"misc"[..], K_MISC),
            (&b"modules"[..], K_MODULES),
            (&b"mounts"[..], K_MOUNTS),
            (&b"net"[..], K_NET_DIR),
            (&b"pagecache"[..], K_PAGECACHE),
            (&b"ffs2stat"[..], K_FFS2STAT),
            (&b"partitions"[..], K_PARTITIONS),
            (&b"softirqs"[..], K_SOFTIRQS),
            (&b"stat"[..], K_PROC_STAT),
            (&b"swaps"[..], K_SWAPS),
            (&b"sys"[..], K_SYS_DIR),
            (&b"uptime"[..], K_UPTIME),
            (&b"version"[..], K_VERSION),
            (&b"vmstat"[..], K_VMSTAT),
        ] {
            emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
        }
        unsafe {
            for i in 0..sched::MAX_TASKS as u32 {
                if let Some(t) = sched::task_mut(i) {
                    if (*t).used != 0 && (*t).tgid == i {
                        let mut nb = [0u8; 12];
                        let n = format_into(&mut nb, format_args!("{}", i));
                        emit!(&nb[..n], stable_ino(Entry::new(K_PID_DIR, i)), 4u8);
                    }
                }
            }
        }
        return Ok((used, idx));
    }
    if e.kind == K_PID_DIR {
        for (name, kind) in [
            (&b"auxv"[..], K_AUXV),
            (&b"cgroup"[..], K_CGROUP),
            (&b"children"[..], K_CHILDREN),
            (&b"cmdline"[..], K_CMDLINE),
            (&b"comm"[..], K_COMM),
            (&b"cpuset"[..], K_CPUSET),
            (&b"environ"[..], K_ENVIRON),
            (&b"io"[..], K_IO),
            (&b"limits"[..], K_LIMITS),
            (&b"maps"[..], K_MAPS),
            (&b"mountinfo"[..], K_MOUNTINFO),
            (&b"mounts"[..], K_MOUNTS),
            (&b"oom_score_adj"[..], K_OOM_SCORE_ADJ),
            (&b"personality"[..], K_PERSONALITY),
            (&b"sched"[..], K_SCHED),
            (&b"schedstat"[..], K_SCHEDSTAT),
            (&b"smaps"[..], K_SMAPS),
            (&b"smaps_rollup"[..], K_SMAPS_ROLLUP),
            (&b"stack"[..], K_STACK),
            (&b"stat"[..], K_STAT),
            (&b"statm"[..], K_STATM),
            (&b"status"[..], K_STATUS),
            (&b"wchan"[..], K_WCHAN),
        ] {
            emit!(name, stable_ino(Entry::new(kind, e.pid)), 8u8);
        }
        emit!(b"fd", stable_ino(Entry::new(K_FD_DIR, e.pid)), 4u8);
        emit!(b"fdinfo", stable_ino(Entry::new(K_FDINFO_DIR, e.pid)), 4u8);
        emit!(b"net", stable_ino(Entry::new(K_NET_DIR, e.pid)), 4u8);
        emit!(b"ns", stable_ino(Entry::new(K_NS_DIR, e.pid)), 4u8);
        emit!(b"task", stable_ino(Entry::new(K_TASK_DIR, e.pid)), 4u8);
        return Ok((used, idx));
    }
    if e.kind == K_TASK_DIR {
        let leader = unsafe { task_ptr(e.pid) };
        if leader.is_null() {
            return Err(ENOENT);
        }
        let tgid = unsafe { (*leader).tgid };
        unsafe {
            for i in 0..sched::MAX_TASKS as u32 {
                if let Some(t) = sched::task_mut(i) {
                    if (*t).used != 0 && (*t).tgid == tgid {
                        let mut nb = [0u8; 12];
                        let n = format_into(&mut nb, format_args!("{}", i));
                        emit!(&nb[..n], stable_ino(Entry::new(K_PID_DIR, i)), 4u8);
                    }
                }
            }
        }
        return Ok((used, idx));
    }
    if e.kind == K_NS_DIR {
        for (name, kind) in [
            (&b"ipc"[..], 3u8),
            (&b"mnt"[..], 0u8),
            (&b"pid"[..], 2u8),
            (&b"uts"[..], 1u8),
        ] {
            emit!(
                name,
                stable_ino(Entry { kind: K_NS_LINK, pid: e.pid, arg: kind as u32 }),
                10u8
            );
        }
        return Ok((used, idx));
    }
    if e.kind == K_FDINFO_DIR {
        let table = unsafe { task_fd_table(e.pid) };
        if !table.is_null() {
            let high = unsafe { fdtable::high_water(table) }.min(fdtable::FD_HARD_MAX);
            for fd in 0..high {
                if !unsafe { fdtable::is_valid(table, fd as i32) } {
                    continue;
                }
                let mut name = [0u8; 12];
                let n = format_into(&mut name, format_args!("{}", fd));
                emit!(&name[..n], 0x4649_0000_0000_0000u64 | fd as u64, 8u8);
            }
        }
        return Ok((used, idx));
    }
    if e.kind == K_NET_DIR {
            // A fixed, ordered set; Linux lists the same names here.  Only the
            // files this layer implements are advertised, so a tool that walks
            // the directory never opens a path that returns ENOENT.
            for (name, kind) in [
                (&b"dev"[..], K_NET_DEV),
                (&b"if_inet6"[..], K_NET_IF_INET6),
                (&b"tcp"[..], K_NET_TCP),
                (&b"tcp6"[..], K_NET_TCP6),
                (&b"udp"[..], K_NET_UDP),
                (&b"udp6"[..], K_NET_UDP6),
                (&b"unix"[..], K_NET_UNIX),
                (&b"route"[..], K_NET_ROUTE),
                (&b"arp"[..], K_NET_ARP),
                (&b"protocols"[..], K_NET_PROTOCOLS),
                (&b"sockstat"[..], K_SOCKSTAT),
                (&b"sockstat6"[..], K_SOCKSTAT6),
                (&b"netlink"[..], K_NET_NETLINK),
                (&b"packet"[..], K_NET_PACKET),
                (&b"raw"[..], K_NET_RAW),
                (&b"raw6"[..], K_NET_RAW),
                (&b"igmp"[..], K_NET_IGMP),
                (&b"snmp"[..], K_NET_SNMP),
                (&b"snmp6"[..], K_NET_SNMP6),
            ] {
                // The per-task view (`/proc/<pid>/net`) carries the target's
                // pid in the inode, so `stat` reports that task as the owner
                // while the rows remain the single network namespace's.
                emit!(name, stable_ino(Entry::new(kind, e.pid)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_DIR {
            for (name, kind) in [
                (&b"fs"[..], K_SYS_FS_DIR),
                (&b"kernel"[..], K_SYS_KERNEL_DIR),
                (&b"net"[..], K_SYS_NET_DIR),
                (&b"vm"[..], K_SYS_VM_DIR),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 4u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_NET_DIR {
            for (name, kind) in [
                (&b"core"[..], K_SYS_NET_CORE_DIR),
                (&b"ipv4"[..], K_SYS_NET_IPV4_DIR),
                (&b"ipv6"[..], K_SYS_NET_IPV6_DIR),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 4u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_NET_CORE_DIR {
            emit!(
                b"somaxconn",
                stable_ino(Entry::new(K_SYS_NET_CORE_SOMAXCONN, 0)),
                8u8
            );
            break;
        }
        if e.kind == K_SYS_NET_IPV4_DIR {
            for (name, kind) in [
                (&b"ip_default_ttl"[..], K_SYS_NET_IPV4_DEFAULT_TTL),
                (&b"ip_forward"[..], K_SYS_NET_IPV4_FORWARD),
                (&b"ip_local_port_range"[..], K_SYS_NET_IPV4_PORT_RANGE),
                (&b"tcp_fin_timeout"[..], K_SYS_NET_IPV4_FIN_TIMEOUT),
                (&b"tcp_syncookies"[..], K_SYS_NET_IPV4_SYNCOOKIES),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_NET_IPV6_DIR {
            emit!(b"conf", stable_ino(Entry::new(K_SYS_NET_IPV6_CONF_DIR, 0)), 4u8);
            break;
        }
        if e.kind == K_SYS_NET_IPV6_CONF_DIR {
            emit!(b"all", stable_ino(Entry::new(K_SYS_NET_IPV6_ALL_DIR, 0)), 4u8);
            break;
        }
        if e.kind == K_SYS_NET_IPV6_ALL_DIR {
            for (name, kind) in [
                (&b"disable_ipv6"[..], K_SYS_NET_IPV6_DISABLE),
                (&b"forwarding"[..], K_SYS_NET_IPV6_FORWARDING),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_KERNEL_DIR {
            for (name, kind) in [
                (&b"cap_last_cap"[..], K_SYS_KERNEL_CAP_LAST_CAP),
                (&b"dmesg_restrict"[..], K_SYS_KERNEL_DMESG_RESTRICT),
                (&b"domainname"[..], K_SYS_KERNEL_DOMAINNAME),
                (&b"hostname"[..], K_SYS_KERNEL_HOSTNAME),
                (&b"msgmax"[..], K_SYS_KERNEL_MSGMAX),
                (&b"msgmnb"[..], K_SYS_KERNEL_MSGMNB),
                (&b"msgmni"[..], K_SYS_KERNEL_MSGMNI),
                (&b"numa_balancing"[..], K_SYS_KERNEL_NUMA_BALANCING),
                (&b"osrelease"[..], K_SYS_KERNEL_OSRELEASE),
                (&b"ostype"[..], K_SYS_KERNEL_OSTYPE),
                (&b"panic"[..], K_SYS_KERNEL_PANIC),
                (&b"panic_on_oops"[..], K_SYS_KERNEL_PANIC_ON_OOPS),
                (&b"pid_max"[..], K_SYS_KERNEL_PID_MAX),
                (&b"print-fatal-signals"[..], K_SYS_KERNEL_PRINT_FATAL_SIGNALS),
                (&b"random"[..], K_SYS_KERNEL_RANDOM_DIR),
                (&b"randomize_va_space"[..], K_SYS_KERNEL_RANDOMIZE_VA_SPACE),
                (&b"sched_autogroup_enabled"[..], K_SYS_KERNEL_SCHED_AUTOGROUP),
                (&b"sched_child_runs_first"[..], K_SYS_KERNEL_SCHED_CHILD_RUNS_FIRST),
                (&b"sem"[..], K_SYS_KERNEL_SEM),
                (&b"semmni"[..], K_SYS_KERNEL_SEMMNI),
                (&b"semmns"[..], K_SYS_KERNEL_SEMMNS),
                (&b"semmsl"[..], K_SYS_KERNEL_SEMMSL),
                (&b"semopm"[..], K_SYS_KERNEL_SEMOPM),
                (&b"shmmax"[..], K_SYS_KERNEL_SHMMAX),
                (&b"shmmni"[..], K_SYS_KERNEL_SHMMNI),
                (&b"threads-max"[..], K_SYS_KERNEL_THREADS_MAX),
                (&b"version"[..], K_SYS_KERNEL_VERSION),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_KERNEL_RANDOM_DIR {
            emit!(
                b"boot_id",
                stable_ino(Entry::new(K_SYS_KERNEL_RANDOM_BOOT_ID, 0)),
                8u8
            );
            emit!(
                b"uuid",
                stable_ino(Entry::new(K_SYS_KERNEL_RANDOM_UUID, 0)),
                8u8
            );
            emit!(
                b"entropy_avail",
                stable_ino(Entry::new(K_SYS_KERNEL_RANDOM_ENTROPY, 0)),
                8u8
            );
            break;
        }
        if e.kind == K_SYS_VM_DIR {
            for (name, kind) in [
                (&b"max_map_count"[..], K_SYS_VM_MAX_MAP_COUNT),
                (&b"min_free_kbytes"[..], K_SYS_VM_MIN_FREE_KBYTES),
                (&b"mmap_min_addr"[..], K_SYS_VM_MMAP_MIN_ADDR),
                (&b"nr_hugepages"[..], K_SYS_VM_NR_HUGEPAGES),
                (&b"overcommit_memory"[..], K_SYS_VM_OVERCOMMIT),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_FS_DIR {
            for (name, kind) in [
                (&b"file-max"[..], K_SYS_FS_FILE_MAX),
                (&b"file-nr"[..], K_SYS_FS_FILE_NR),
                (&b"inode-max"[..], K_SYS_FS_INODE_MAX),
                (&b"inode-nr"[..], K_SYS_FS_INODE_NR),
                (&b"inotify"[..], K_SYS_FS_INOTIFY_DIR),
                (&b"mqueue"[..], K_SYS_FS_MQUEUE_DIR),
                (&b"nr_open"[..], K_SYS_FS_NR_OPEN),
                (&b"overflowgid"[..], K_SYS_FS_OVERFLOWGID),
                (&b"overflowuid"[..], K_SYS_FS_OVERFLOWUID),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_FS_INOTIFY_DIR {
            for (name, kind) in [
                (&b"max_queued_events"[..], K_SYS_FS_INOTIFY_QUEUED),
                (&b"max_user_instances"[..], K_SYS_FS_INOTIFY_INSTANCES),
                (&b"max_user_watches"[..], K_SYS_FS_INOTIFY_WATCHES),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_FS_MQUEUE_DIR {
            for (name, kind) in [
                (&b"msg_max"[..], K_SYS_FS_MQUEUE_MSG_MAX),
                (&b"msgsize_max"[..], K_SYS_FS_MQUEUE_MSGSIZE_MAX),
                (&b"queues_max"[..], K_SYS_FS_MQUEUE_QUEUES_MAX),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        let table = unsafe { task_fd_table(e.pid) };
        if !table.is_null() {
            let high = unsafe { fdtable::high_water(table) }.min(fdtable::FD_HARD_MAX);
            for fd in 0..high {
                if !unsafe { fdtable::is_valid(table, fd as i32) } {
                    continue;
                }
                let mut name = [0u8; 12];
                let n = format_into(&mut name, format_args!("{}", fd));
                emit!(&name[..n], 0x4644_0000_0000_0000u64 | fd as u64, 10u8);
                if used >= out.len() {
                    break;
                }
            }
        }
        break;
    }
    Ok((used, idx))
}

pub fn read_limit() -> usize {
    // Linux proc reads may be short; keeping one generation inside 8 KiB
    // bounds the syscall stack frame and keeps large maps streaming.
    8192
}
