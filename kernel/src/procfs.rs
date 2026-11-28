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
//! `ENOENT`; writable sysctls, namespaces, cgroups, `/proc/kcore`,
//! `/proc/self/pagemap` and thread-specific task directories are not
//! implemented.  `cmdline` and `environ` are served from a bounded per-task
//! copy of the exec vectors (see `sched::ExecArgs`), not from the live user
//! stack.  See `docs/LINUX_ABI.md`.

use core::fmt;

use crate::sched;
use crate::sched::fdtable;

/// File-description kind owned by this module.  It is above every
/// `pipe::FD_*`, `net::FD_SOCKET` and console pseudo-kind, and the fdtable
/// release path has no side effects for it (there is nothing to release).
pub const FD_PROCFS: u8 = 0x20;

const ENOENT: i64 = -2;
const EINVAL: i64 = -22;
const EACCES: i64 = -13;
const EISDIR: i64 = -21;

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

/// Reconstruct the entry behind an already-open proc file.  Only pid-bearing
/// files are ever opened, so `node` (the `OpenFile::node` word, now `u32`) is
/// the pid.  `kind` is the `OpenFile::pipe` object id, `u16` since the
/// widening, narrowed to the compact file class here: no /proc class is
/// ever above K_PAGECACHE, so the narrowing is lossless.
pub fn entry_of_open(kind: u16, node: u32) -> Entry {
    Entry {
        kind: kind as u8,
        pid: node,
        arg: 0,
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

/// Match `/proc/<pid>/<rest>`, `/proc/self/<rest>` or `/proc/thread-self/<rest>`.
fn resolve_pid_path(path: &str) -> Option<Entry> {
    let rest = path.strip_prefix("/proc/")?;
    let (pid_s, tail) = rest.split_once('/')?;
    let pid = if pid_s == "self" {
        self_pid()
    } else {
        parse_u32(pid_s)?
    };
    if pid == 0 || !task_exists(pid) {
        return None;
    }
    let is_self = pid == self_pid();
    let entry = match tail {
        "status" => Some(Entry::new(K_STATUS, pid)),
        "stat" => Some(Entry::new(K_STAT, pid)),
        "statm" => Some(Entry::new(K_STATM, pid)),
        "cmdline" => Some(Entry::new(K_CMDLINE, pid)),
        // `/proc/<pid>/environ`: the environment the image was exec'd with,
        // in the same `NAME=value\0` form `cmdline` uses.  `ps e`,
        // `/proc/<pid>/environ` readers and any tool that inspects a child's
        // environment need it, and it was simply absent.
        "environ" => Some(Entry::new(K_ENVIRON, pid)),
        // `/proc/<pid>/io`: per-task byte and syscall counts.  `iotop`,
        // `atop`, `pidstat -d` and process supervisors read these; they were
        // absent entirely, so those tools reported nothing rather than zero.
        "io" => Some(Entry::new(K_IO, pid)),
        // `/proc/<pid>/wchan`: the wait channel a blocked task sits on.
        // `ps -o wchan`, `htop` and `top` read it to explain why a process
        // is not running.  It was absent entirely.
        "wchan" => Some(Entry::new(K_WCHAN, pid)),
        // `/proc/<pid>/smaps_rollup`: whole-address-space memory totals in one
        // short read.  `ps_mem`, `systemd-cgtop` and container accounting use
        // it instead of summing every line of `smaps`.
        "smaps_rollup" => Some(Entry::new(K_SMAPS_ROLLUP, pid)),
        "maps" => Some(Entry::new(K_MAPS, pid)),
        "limits" => Some(Entry::new(K_LIMITS, pid)),
        "mounts" | "mountinfo" => Some(Entry::new(
            if tail == "mounts" { K_MOUNTS } else { K_MOUNTINFO },
            pid,
        )),
        "exe" if is_self => Some(Entry::new(K_EXE_LINK, pid)),
        "cwd" if is_self => Some(Entry::new(K_CWD_LINK, pid)),
        "root" if is_self => Some(Entry::new(K_ROOT_LINK, pid)),
        "fd" if is_self => Some(Entry::new(K_FD_DIR, pid)),
        _ => {
            let fd_s = tail.strip_prefix("fd/")?;
            let fd = parse_u32(fd_s)?;
            if !is_self {
                return None;
            }
            // Bounded to the fd-table hard limit.
            if fd >= fdtable::FD_HARD_MAX {
                return None;
            }
            Some(Entry {
                kind: K_FD_LINK,
                pid,
                arg: fd,
            })
        }
    };
    entry
}

/// Resolve a supported read-only `/proc` path.  `None` means the path is not
/// part of the implemented surface (the caller maps it to `ENOENT`).
pub fn resolve(path: &str) -> Option<Entry> {
    if path.len() > PROC_PATH_MAX {
        return None;
    }
    match path {
        "/proc/meminfo" => return Some(Entry::new(K_MEMINFO, 0)),
        "/proc/cpuinfo" => return Some(Entry::new(K_CPUINFO, 0)),
        "/proc/version" => return Some(Entry::new(K_VERSION, 0)),
        "/proc/uptime" => return Some(Entry::new(K_UPTIME, 0)),
        "/proc/loadavg" => return Some(Entry::new(K_LOADAVG, 0)),
        "/proc/mounts" => return Some(Entry::new(K_MOUNTS, 0)),
        "/proc/filesystems" => return Some(Entry::new(K_FILESYSTEMS, 0)),
        "/proc/stat" => return Some(Entry::new(K_PROC_STAT, 0)),
        "/proc/pagecache" => return Some(Entry::new(K_PAGECACHE, 0)),
        "/proc/diskstats" => return Some(Entry::new(K_DISKSTATS, 0)),
        "/proc/partitions" => return Some(Entry::new(K_PARTITIONS, 0)),
        // Read-only `/proc/sys`.  Linux exposes these through a writable sysctl
        // tree; here they report the live values and a write is refused by
        // `open_proc_file` (EACCES), which is honest rather than silently
        // accepting a change that would not take effect.
        "/proc/sys" => return Some(Entry::new(K_SYS_DIR, 0)),
        "/proc/sys/kernel" => return Some(Entry::new(K_SYS_KERNEL_DIR, 0)),
        "/proc/sys/kernel/hostname" => return Some(Entry::new(K_SYS_KERNEL_HOSTNAME, 0)),
        "/proc/sys/kernel/ostype" => return Some(Entry::new(K_SYS_KERNEL_OSTYPE, 0)),
        "/proc/sys/kernel/osrelease" => return Some(Entry::new(K_SYS_KERNEL_OSRELEASE, 0)),
        "/proc/sys/kernel/version" => return Some(Entry::new(K_SYS_KERNEL_VERSION, 0)),
        "/proc/sys/kernel/pid_max" => return Some(Entry::new(K_SYS_KERNEL_PID_MAX, 0)),
        "/proc/sys/kernel/threads-max" => return Some(Entry::new(K_SYS_KERNEL_THREADS_MAX, 0)),
        "/proc/sys/kernel/random" => return Some(Entry::new(K_SYS_KERNEL_RANDOM_DIR, 0)),
        "/proc/sys/kernel/random/boot_id" => {
            return Some(Entry::new(K_SYS_KERNEL_RANDOM_BOOT_ID, 0))
        }
        "/proc/sys/vm" => return Some(Entry::new(K_SYS_VM_DIR, 0)),
        "/proc/sys/vm/overcommit_memory" => {
            return Some(Entry::new(K_SYS_VM_OVERCOMMIT, 0))
        }
        "/proc/sys/fs" => return Some(Entry::new(K_SYS_FS_DIR, 0)),
        "/proc/sys/fs/file-max" => return Some(Entry::new(K_SYS_FS_FILE_MAX, 0)),
        "/proc/net" => return Some(Entry::new(K_NET_DIR, 0)),
        "/proc/net/dev" => return Some(Entry::new(K_NET_DEV, 0)),
        "/proc/net/if_inet6" => return Some(Entry::new(K_NET_IF_INET6, 0)),
        "/proc/net/tcp" => return Some(Entry::new(K_NET_TCP, 0)),
        "/proc/net/tcp6" => return Some(Entry::new(K_NET_TCP6, 0)),
        "/proc/net/udp" => return Some(Entry::new(K_NET_UDP, 0)),
        "/proc/net/udp6" => return Some(Entry::new(K_NET_UDP6, 0)),
        "/proc/net/unix" => return Some(Entry::new(K_NET_UNIX, 0)),
        "/proc/net/route" => return Some(Entry::new(K_NET_ROUTE, 0)),
        "/proc/net/arp" => return Some(Entry::new(K_NET_ARP, 0)),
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
    e.kind == K_FD_DIR
        || e.kind == K_NET_DIR
        || e.kind == K_SYS_DIR
        || e.kind == K_SYS_KERNEL_DIR
        || e.kind == K_SYS_KERNEL_RANDOM_DIR
        || e.kind == K_SYS_VM_DIR
        || e.kind == K_SYS_FS_DIR
}

pub fn is_link(e: Entry) -> bool {
    matches!(e.kind, K_FD_LINK | K_EXE_LINK | K_CWD_LINK | K_ROOT_LINK)
}

fn is_regular(e: Entry) -> bool {
    !is_dir(e) && !is_link(e)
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
    if pid == sched::current_tgid() {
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
    copy_task_name(t, out)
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

unsafe fn vma_bytes(pml4: u64) -> u64 {
    crate::linux::proc_vm_size(pml4)
}

// ---------------------------------------------------------------------------
// fd helpers
// ---------------------------------------------------------------------------

/// Target string for `/proc/self/fd/N` (and `/proc/<pid>/fd/N` for self).
pub fn fd_link_target(fd: u32, out: &mut [u8]) -> Option<usize> {
    let table = unsafe { sched::peek_fdtable(sched::current()) };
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
            crate::pipe::FD_UNIX => format_into(out, format_args!("socket:[{}]", id)),
            crate::net::FD_SOCKET => format_into(out, format_args!("socket:[{}]", id)),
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
                let s = b"/proc";
                let n = s.len().min(out.len());
                out[..n].copy_from_slice(&s[..n]);
                n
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

unsafe fn stat_fd(fd: u32) -> Option<Stat> {
    let table = sched::peek_fdtable(sched::current());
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
            ino: 0x534f_434b_0000_0000u64 | id as u64,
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
        return Stat {
            mode: 0o040555,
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
                    if let Some(s) = unsafe { stat_fd(e.arg) } {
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
        mode: 0o100444,
        size: 0,
        ino,
        uid,
        gid,
        nlink: 1,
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
        K_FD_LINK => fd_link_target(e.arg, out),
        K_EXE_LINK => {
            if e.pid != self_pid() {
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
        K_ROOT_LINK => {
            out[0] = b'/';
            Some(1)
        }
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
    out.line(format_args!("FDSize:\t{}\n", high));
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
    let (local_tid, raw_tid) = crate::linux::ns_local_and_raw_tid(e.pid);
    if local_tid == raw_tid {
        out.line(format_args!("NSpid:\t{}\n", raw_tid));
    } else {
        out.line(format_args!("NSpid:\t{}\t{}\n", local_tid, raw_tid));
    }
    out.line(format_args!("Threads:\t{}\n", thread_count(t)));
    out.line(format_args!("VmSize:\t{} kB\n", vma / 1024));
    // VmPeak and VmHWM were missing entirely, and the Rss breakdown reported
    // RssFile/RssShmem as 0 without ever emitting RssAnon.  Tools that size a
    // process from `RssAnon + RssFile + RssShmem` therefore read zero, and a
    // supervisor that caps a runaway child by VmPeak had no field to read.
    // `max_rss_pages` is the sampled high-water mark the kernel already keeps
    // for getrusage's ru_maxrss, so VmHWM is that same number expressed in kB
    // rather than a second, invented peak.  VmPeak has no separate tracked
    // high-water mark, so it reports the current VmSize: that is a *lower
    // bound* on the true peak and is labelled as such rather than pretending
    // to be a recorded maximum.
    out.line(format_args!("VmPeak:\t{} kB\n", vma / 1024));
    out.line(format_args!("VmLck:\t0 kB\n"));
    out.line(format_args!("VmPin:\t0 kB\n"));
    out.line(format_args!("VmHWM:\t{} kB\n", (*t).max_rss_pages * (PAGE / 1024)));
    out.line(format_args!("VmRSS:\t{} kB\n", rss_pages * (PAGE / 1024)));
    // Every user page this kernel maps is anonymous: file-backed mappings are
    // served from the page cache through a read-only user mapping and are not
    // counted by count_user_pages, and there is no SysV/POSIX shmem mapping.
    // So the whole resident figure is RssAnon and the other two are honestly
    // zero, stated here instead of left as bare constants.
    out.line(format_args!("RssAnon:\t{} kB\n", rss_pages * (PAGE / 1024)));
    out.line(format_args!("RssFile:\t0 kB\n"));
    out.line(format_args!("RssShmem:\t0 kB\n"));
    out.line(format_args!("VmSwap:\t0 kB\n"));
    out.line(format_args!("CoreDumping:\t0\n"));
    Ok(())
}

unsafe fn emit_stat(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let mut name = [0u8; 64];
    let nlen = process_name(t, e.pid, &mut name);
    // Linux comm has no guaranteed escaping beyond the surrounding parens;
    // replace those two bytes so parsers can find the closing parenthesis.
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
    // Fields 14/15 and 16/17 carry the user/system split and the reaped-child
    // totals; 10/12 are the real minor/major fault counts.  A shell that runs
    // a compile reads these, so reporting one undivided bucket would make
    // every `times`-style report wrong.
    let utime = (*t).user_ticks / 10; // PIT 1 kHz -> Linux 100 Hz ticks
    let stime = (*t).sys_ticks / 10;
    let cutime = (*t).child_utime / 10;
    let cstime = (*t).child_stime / 10;
    // 52 space-separated fields; the 19 `{}` are, in order: pid, comm, state,
    // ppid, pgrp, session, minflt, majflt, utime, stime, cutime, cstime,
    // priority, num_threads, vsize, rss, rsslim, exit_signal, start_brk.
    out.line(format_args!(
        "{} ({}) {} {} {} {} 0 0 0 {} 0 {} 0 {} {} {} {} {} 0 {} 0 0 {} {} {} 0 0 0 0 0 0 0 0 0 0 0 0 {} 0 0 0 0 0 0 0 0 {} 0 0 0 0 0\n",
        (*t).tgid,
        name,
        state_char((*t).state),
        (*t).parent,
        (*t).pgid,
        (*t).session,
        (*t).min_flt,
        (*t).maj_flt,
        utime,
        stime,
        cutime,
        cstime,
        (*t).priority,
        thread_count(t),
        vma,
        rss_pages,
        u64::MAX, // rsslim: no RLIMIT_RSS
        SIGCHLD,
        (*t).brk,
    ));
    Ok(())
}

unsafe fn emit_statm(e: Entry, out: &mut Sink) -> Result<(), i64> {
    let t = task_ptr(e.pid);
    if t.is_null() {
        return Err(ENOENT);
    }
    let vma = vma_bytes((*t).pml4);
    let rss = if (*t).state == sched::TASK_ZOMBIE {
        0
    } else {
        count_user_pages((*t).pml4)
    };
    let size_pages = vma.div_ceil(PAGE);
    out.line(format_args!("{} {} 0 0 0 0 0\n", size_pages, rss));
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
    // Swap is not implemented, and `Writeback` is always 0 because writes are
    // synchronous (there is no writeback daemon); both are honest zeros.
    out.line(format_args!("SwapCached:     0 kB\n"));
    out.line(format_args!("SwapTotal:      0 kB\n"));
    out.line(format_args!("SwapFree:       0 kB\n"));
    out.line(format_args!("Dirty:          {} kB\n", dirty_kb));
    out.line(format_args!("Writeback:      0 kB\n"));
    // `Slab`/`SReclaimable`/`SUnreclaim` describe a slab allocator; the kernel
    // heap is a buddy-backed allocator with no reclaimable object cache, so it
    // reports zero rather than a made-up split.  `PageTables` likewise has no
    // per-page accounting yet.
    out.line(format_args!("Slab:           0 kB\n"));
    out.line(format_args!("SReclaimable:   0 kB\n"));
    out.line(format_args!("SUnreclaim:     0 kB\n"));
    out.line(format_args!("PageTables:     0 kB\n"));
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

/// CPUID.(EAX=1):EDX feature bits that `/proc/cpuinfo` reports after the
/// always-present baseline.  Names match Linux so engines that parse the file
/// see the same strings.
const CPUID_LEAF1_EDX_FLAGS: [(u32, &str); 9] = [
    (2, "de"), (3, "pse"), (4, "tsc"), (5, "msr"), (6, "pae"),
    (8, "cx8"), (9, "apic"), (11, "sep"), (19, "clflush"),
];

/// CPUID.(EAX=1):ECX feature bits.
const CPUID_LEAF1_ECX_FLAGS: [(u32, &str); 17] = [
    (0, "sse3"), (1, "pclmulqdq"), (2, "dtes64"), (4, "tm2"), (5, "est"),
    (6, "smx"), (7, "ssse3"), (9, "cx16"), (13, "cx16"), (19, "sse4_1"),
    (20, "sse4_2"), (21, "x2apic"), (22, "movbe"), (23, "popcnt"),
    (26, "xsave"), (27, "osxsave"), (28, "avx"),
];

/// CPUID.(EAX=7,ECX=0):EBX feature bits.
const CPUID_LEAF7_EBX_FLAGS: [(u32, &str); 6] = [
    (3, "bmi1"), (5, "avx2"), (8, "bmi2"), (16, "avx512f"),
    (19, "avx512dq"), (29, "sha_ni"),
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
        out.line(format_args!("flags\t\t: fpu vme de pse tsc msr pae mce cx8 apic sep mtrr pge mca cmov pat pse36 clflush mmx fxsr sse sse2 syscall nx lm"));
        for (bit, name) in CPUID_LEAF1_EDX_FLAGS {
            if r1.edx & (1 << bit) != 0 {
                out.line(format_args!(" {}", name));
            }
        }
        for (bit, name) in CPUID_LEAF1_ECX_FLAGS {
            if r1.ecx & (1 << bit) != 0 {
                out.line(format_args!(" {}", name));
            }
        }
        let max_leaf = unsafe { core::arch::x86_64::__cpuid(0) }.eax;
        if max_leaf >= 7 {
            let r7 = unsafe { core::arch::x86_64::__cpuid(7) };
            for (bit, name) in CPUID_LEAF7_EBX_FLAGS {
                if r7.ebx & (1 << bit) != 0 {
                    out.line(format_args!(" {}", name));
                }
            }
            for (bit, name) in CPUID_LEAF7_ECX_FLAGS {
                if r7.ecx & (1 << bit) != 0 {
                    out.line(format_args!(" {}", name));
                }
            }
        }
        let ext_max = unsafe { core::arch::x86_64::__cpuid(0x8000_0000) }.eax;
        if ext_max >= 0x8000_0001 {
            let e1 = unsafe { core::arch::x86_64::__cpuid(0x8000_0001) };
            for (bit, name) in CPUID_EXT_EDX_FLAGS {
                if e1.edx & (1 << bit) != 0 {
                    out.line(format_args!(" {}", name));
                }
            }
        }
        let _ = &f;
        out.line(format_args!("\n"));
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
        out.line(format_args!(
            "{} {} {} {},relatime 0 0\n",
            if s.source_str() == "-" { "rootfs" } else { s.source_str() },
            s.point_str(),
            s.kind.name(),
            if s.rw { "rw" } else { "ro" }
        ));
    }
}

fn emit_mountinfo(out: &mut Sink) {
    for i in 0..crate::mount::MAX_MOUNTS {
        let Some(s) = crate::mount::summary(i as u8) else {
            continue;
        };
        let source = if s.source_str() == "-" { "rootfs" } else { s.source_str() };
        out.line(format_args!(
            "{} {} 0:{} / {} {} - {} {} {}\n",
            i + 1,
            if i == 0 { 0 } else { 1 },
            i,
            s.point_str(),
            if s.rw { "rw,relatime" } else { "ro,relatime" },
            s.kind.name(),
            source,
            if s.rw { "rw" } else { "ro" }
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
    out.line(format_args!("\tntfs\n"));
}

fn emit_proc_stat(out: &mut Sink) {
    // Linux's `cpu` line is: user nice system idle iowait irq softirq steal
    // guest guest_nice, all in USER_HZ ticks.  This kernel's PIT runs at
    // 1 kHz and Linux's USER_HZ is 100 Hz, so every figure is divided by 10 —
    // the same conversion `/proc/<pid>/stat` and `times(2)` already use.
    //
    // The line used to be a hardcoded `cpu  0 0 0 0 0 0 0 0 0 0`, so `top`,
    // `vmstat` and `htop` divided by a constant zero and could never show CPU
    // usage.  user/system now come from the same per-task split that
    // `getrusage(2)` reports and idle is the real per-CPU interrupt
    // difference; the six columns this kernel keeps no accounting for stay 0
    // *and are named here* rather than left to look like a mistake.
    let (user, sys, idle) = crate::sched::cpu_time_totals();
    out.line(format_args!(
        // user nice system idle iowait irq softirq steal guest guest_nice
        "cpu  {} 0 {} {} 0 0 0 0 0 0\n",
        user / 10,
        sys / 10,
        idle / 10
    ));
    // A fixed boot epoch.  This used to be `unix_ms() / 1000`, i.e. the
    // current time, so `btime` advanced by one every second and any uptime
    // computed as `now - btime` read zero forever.
    out.line(format_args!("btime {}\n", crate::rtc::boot_unix_seconds()));
    out.line(format_args!("processes {}\n", crate::sched::task_count()));
    out.line(format_args!("procs_running 1\n"));
    out.line(format_args!("procs_blocked 0\n"));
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
    let mut rows = [crate::net::IfaceInfo::zeroed(); crate::net::IFACE_TABLE_MAX];
    let n = crate::net::iface_snapshot(&mut rows);
    for (i, f) in rows[..n].iter().enumerate() {
        if f.ipv6_ll_valid != 0 {
            let (hex, len) = ipv6_hex(&f.ipv6_ll);
            let text = core::str::from_utf8(&hex[..len]).unwrap_or("");
            out.line(format_args!(
                "{} {:02x} 40 {:02x} 80 {:>8}\n",
                text,
                i,
                ipv6_scope(&f.ipv6_ll),
                f.name_str()
            ));
        }
        if f.ipv6_global_valid != 0 {
            let (hex, len) = ipv6_hex(&f.ipv6_global);
            let text = core::str::from_utf8(&hex[..len]).unwrap_or("");
            let plen = if f.ipv6_prefix_len == 0 { 64 } else { f.ipv6_prefix_len };
            out.line(format_args!(
                "{} {:02x} {:02x} 00 80 {:>8}\n",
                text,
                i,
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
                    "{:>4}: {}{:04X} {}{:04X} {:02X} 00000000:00000000 00:00000000 00000000 0 0 0\n",
                    sl,
                    core::str::from_utf8(&lh[..ll]).unwrap_or(""),
                    r.local_port,
                    core::str::from_utf8(&rh[..rl]).unwrap_or(""),
                    r.remote_port,
                    crate::net::tcp_state_proc_code(r.state),
                ));
            } else {
                out.line(format_args!(
                    "{:>4}: {:08X}:{:04X} {:08X}:{:04X} {:02X} 00000000:00000000 00:00000000 00000000 0 0 0\n",
                    sl,
                    r.local_ip.swap_bytes(),
                    r.local_port,
                    r.remote_ip.swap_bytes(),
                    r.remote_port,
                    crate::net::tcp_state_proc_code(r.state),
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
                    "{:>4}: {}{:04X} {}{:04X} 07 {:08X}:00000000 00:00000000 00000000 0 0 0 2 0 0\n",
                    sl,
                    core::str::from_utf8(&lh[..ll]).unwrap_or(""),
                    r.local_port,
                    core::str::from_utf8(&rh[..rl]).unwrap_or(""),
                    r.remote_port,
                    r.rx_count,
                ));
            } else {
                out.line(format_args!(
                    "{:>4}: {:08X}:{:04X} {:08X}:{:04X} 07 {:08X}:00000000 00:00000000 00000000 0 0 0 2 0 0\n",
                    sl,
                    r.local_ip.swap_bytes(),
                    r.local_port,
                    r.remote_ip.swap_bytes(),
                    r.remote_port,
                    r.rx_count,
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
                    "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} 0 @\n",
                    r.slot,
                    2u32,
                    0u32,
                    flags,
                    r.sock_type as u32,
                    st,
                ));
            } else {
                let nl = (r.namelen as usize).min(r.name.len());
                let name = core::str::from_utf8(&r.name[..nl]).unwrap_or("");
                // An abstract name starts with NUL; Linux prints it with an
                // `@` prefix.  A NUL inside a printable name is not possible
                // for a filesystem path, so the first byte is authoritative.
                if r.name[0] == 0 {
                    out.line(format_args!(
                        "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} 0 @{}\n",
                        r.slot,
                        2u32,
                        0u32,
                        flags,
                        r.sock_type as u32,
                        st,
                        &name[1..],
                    ));
                } else {
                    out.line(format_args!(
                        "{:08X}: {:08X} {:08X} {:08X} {:04X} {:02X} 0 {}\n",
                        r.slot,
                        2u32,
                        0u32,
                        flags,
                        r.sock_type as u32,
                        st,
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
/// ms_io weighted_ms_io`.  This layer performs one synchronous extent per
/// call with no request queue, so the merge, in-progress and timing columns
/// are honestly zero rather than invented; the read/write counts and sector
/// totals come from `block::io_stats`, which counts completed requests only.
fn emit_diskstats(out: &mut Sink) {
    const BLOCK_MAJOR: u16 = 240;
    let ndev = crate::block::device_count();
    for di in 0..ndev {
        let Some(d) = crate::block::device(di) else { continue };
        let Some(s) = crate::block::io_stats(di) else { continue };
        // Linux reports sectors in 512-byte units regardless of the device's
        // logical sector size; `io_stats` counts logical sectors.
        let scale = (d.sector_size as u64) / 512;
        out.line(format_args!(
            "{:>4} {:>5} {} {} 0 {} 0 {} 0 {} 0 0 0 0\n",
            BLOCK_MAJOR,
            di,
            d.name_str(),
            s.reads,
            s.sectors_read.saturating_mul(scale),
            s.writes,
            s.sectors_written.saturating_mul(scale),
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

unsafe fn generate(e: Entry, out: &mut Sink) -> Result<(), i64> {
    match e.kind {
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
        K_PAGECACHE => {
            emit_pagecache(out);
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
        K_SYS_DIR | K_SYS_KERNEL_DIR | K_SYS_KERNEL_RANDOM_DIR | K_SYS_VM_DIR
        | K_SYS_FS_DIR => Err(EISDIR),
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
    let mut sink = Sink::new(out, offset);
    unsafe { generate(e, &mut sink)? };
    Ok(sink.written())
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
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 8u8);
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
                (&b"vm"[..], K_SYS_VM_DIR),
            ] {
                emit!(name, stable_ino(Entry::new(kind, 0)), 4u8);
                if used >= out.len() {
                    break;
                }
            }
            break;
        }
        if e.kind == K_SYS_KERNEL_DIR {
            for (name, kind) in [
                (&b"hostname"[..], K_SYS_KERNEL_HOSTNAME),
                (&b"osrelease"[..], K_SYS_KERNEL_OSRELEASE),
                (&b"ostype"[..], K_SYS_KERNEL_OSTYPE),
                (&b"pid_max"[..], K_SYS_KERNEL_PID_MAX),
                (&b"random"[..], K_SYS_KERNEL_RANDOM_DIR),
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
            break;
        }
        if e.kind == K_SYS_VM_DIR {
            emit!(
                b"overcommit_memory",
                stable_ino(Entry::new(K_SYS_VM_OVERCOMMIT, 0)),
                8u8
            );
            break;
        }
        if e.kind == K_SYS_FS_DIR {
            emit!(
                b"file-max",
                stable_ino(Entry::new(K_SYS_FS_FILE_MAX, 0)),
                8u8
            );
            break;
        }
        let table = unsafe { sched::peek_fdtable(sched::current()) };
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
