#!/usr/bin/env python3
"""Generate the Linux x86_64 syscall coverage matrix for FerrumOS.

The matrix is derived from executable sources, not prose:

  * `kernel/src/linux_abi/numbers.rs` is the x86_64 syscall table;
  * `kernel/src/linux.rs` is the live dispatch (`linux_syscall_dispatch`);
  * `tests/linux/*.c` supplies direct syscall-number references;
  * `tests/linux/required-syscalls.txt` is the 100-call host headless Firefox
    checklist (a lower bound observed with strace on a real Linux host).

Usage:
    python3 tests/linux/syscall_matrix.py            # write the TSV
    python3 tests/linux/syscall_matrix.py --check    # fail if it is stale
    python3 tests/linux/syscall_matrix.py --stdout   # print it
"""
from __future__ import annotations

import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
NUMBERS = os.path.join(ROOT, "kernel", "src", "linux_abi", "numbers.rs")
LINUX = os.path.join(ROOT, "kernel", "src", "linux.rs")
TESTS = os.path.join(ROOT, "tests", "linux")
OUT = os.path.join(TESTS, "syscall-matrix.tsv")

# Hand-maintained notes for calls whose implementation is narrower than the
# Linux contract.  Keep this list short and exact; the code is authoritative.
NOTES = {
    "ioctl": "driver-specific subset (console/PTY/evdev/drm/audio); no generic TTY ioctl coverage",
    "seccomp": "strict + classic-BPF filter mode; NNP or CAP_SYS_ADMIN gate; ALLOW/ERRNO/KILL/TRAP/LOG; fork/exec inheritance, COW chains, TSYNC/TSYNC_ESRCH; GET_NOTIF_SIZES; no listener fd/user-notif delivery/ptrace-log",
    "futex": "WAIT/WAKE/WAIT_BITSET/WAKE_BITSET/REQUEUE/CMP_REQUEUE; robust wakes; no PI/requeue-PI/NUMA",
    "madvise": "subset (NORMAL/RANDOM/SEQUENTIAL/WILLNEED/DONTNEED/FREE/REMOVE/DONTFORK/DOFORK/WIPEONFORK/KEEPONFORK/POPULATE_READ/POPULATE_WRITE/...); REMOVE zeroes a MAP_SHARED file range through the VFS write path and drops its PTEs (it does not reclaim sparse blocks: FFS2 PUNCH_HOLE is a zero-fill); DONTFORK sets VM_DONTCOPY and WIPEONFORK sets VM_WIPEONFORK, both applied by clone_fork_flags at fork; POPULATE_READ/WRITE really faults the range and reports EINVAL for a protection that forbids it and ENOMEM for a hole; no HUGEPAGE/COLLAPSE",
    "mremap": "MREMAP_MAYMOVE/FIXED/MAYMOVE|FIXED plus MREMAP_DONTUNMAP (requires MAYMOVE and an unchanged length; source keeps its VMA and faults fresh pages; uffd registration copied to the new range)",
    "mmap": "private/shared anon+file, MAP_FIXED; no MAP_HUGETLB/MAP_SYNC/memfd sealing",
    "mlock": "modeled (accounting/no-op); no forced physical residency guarantee",
    "mlock2": "same as mlock; MLOCK_ONFAULT accepted as a no-op? see sys_mlock2",
    "mlockall": "modeled (accounting); no physical residency guarantee",
    "sched_setaffinity": "accepts the mask but ring-3 tasks stay BSP-pinned (CPU 0)",
    "sched_getaffinity": "reports the single CPU 0 mask",
    "sched_getparam": "SCHED_OTHER priority 0 only",
    "sched_setparam": "SCHED_OTHER priority 0 only; other priorities EINVAL",
    "sched_setscheduler": "SCHED_OTHER only; FIFO/RR/BATCH/IDLE/DEADLINE return EPERM",
    "sched_getscheduler": "always SCHED_OTHER",
    "getcpu": "always CPU 0, node 0 (ring-3 tasks are BSP-pinned)",
    "membarrier": "QUERY + GLOBAL/GLOBAL_EXPEDITED + registered PRIVATE_EXPEDITED[_SYNC_CORE/_RSEQ] + GET_REGISTRATIONS; per-mm registration copied by fork and dropped by exec; single-user-CPU/x86-TSO no-op barrier is correct",
    "rseq": "registration + CPU 0 (a second registration is EINVAL like Linux); no restartable-sequence handler or migration update",
    "prctl": "PDEATHSIG/dumpable/name/no_new_privs, real CAPBSET_READ/DROP and CAP_AMBIENT raise/lower/read/clear; no speculation controls",
    "epoll_pwait": "sigmask ignored; pending signals checked between polls",
    "epoll_pwait2": "timespec deadline real; sigmask ignored; no absolute-clock variant",
    "eventfd2": "fixed 8-slot kernel table; slots are not reclaimed on close",
    "timerfd_create": "fixed 8-slot kernel table; slots are not reclaimed on close",
    "epoll_create1": "fixed 32-slot kernel table; slots are not reclaimed on close",
    "signalfd": "deprecated form; signalfd4 carries flags; 128-byte siginfo from the bounded queue",
    "signalfd4": "standard/RT siginfo payloads and SI_CHLD; no SI_TIMER/fault detail",
    "statx": "basic stats + STATX_MNT_ID always and STATX_BTIME when the filesystem records a birth time (FFS2); no DIO-alignment attributes",
    "getrlimit": "all 16 Linux resources answer from one source of truth: RLIMIT_NOFILE live, RLIMIT_STACK = the mapped stack, NPROC = task-table ceiling, SIGPENDING/MSGQUEUE/NICE/RTPRIO real; the rest RLIM_INFINITY",
    "setrlimit": "RLIMIT_NOFILE has live storage; every other resource is fixed, so a differing request returns EPERM instead of being accepted and ignored",
    "prlimit64": "query all 16 resources; set RLIMIT_NOFILE; a differing set on a fixed resource returns EPERM",
    "access": "real-ID DAC via VFS fsuid translation; no per-directory search audit",
    "faccessat": "legacy form; flags-bearing calls use faccessat2",
    "faccessat2": "AT_EACCESS/AT_SYMLINK_NOFOLLOW/AT_EMPTY_PATH; mode bits 0..7 only",
    "setfsuid": "per-thread fsuid; always returns the previous id (no errno path); CAP_SETUID gated; VFS honours it",
    "setfsgid": "per-thread fsgid; always returns the previous id; CAP_SETGID gated",
    "add_key": "user/keyring types; 64-byte desc, 32767-byte payload, 32 keys + 16 KiB per uid, 32 links/keyring; in-place user update; ENODEV unknown type",
    "request_key": "searches dest then thread/process/session keyrings; no /sbin/request-key upcall (absent key is ENOKEY)",
    "keyctl": "GET_KEYRING_ID/JOIN/UPDATE/REVOKE/CHOWN/SETPERM/DESCRIBE/CLEAR/LINK/UNLINK/SEARCH/READ/INVALIDATE; real per-class permissions and refcounted cleanup; other commands EOPNOTSUPP",
    "fchmodat": "legacy form; ignores the fourth register (Linux does too)",
    "fchmodat2": "flags 0/AT_SYMLINK_NOFOLLOW/AT_EMPTY_PATH; symlink chmod EOPNOTSUPP",
    "clone": "CLONE_VM/FS/FILES/SIGHAND/THREAD/SYSVSEM/SETTLS/*SETTID/CLEARTID/VFORK",
    "clone3": "version-0 args; CLONE_PIDFD leader pidfds; CLONE_CLEAR_SIGHAND; set_tid/cgroup unsupported; exit_signal SIGCHLD only",
    "wait4": "WNOHANG/WUNTRACED/WCONTINUED subset",
    "waitid": "WEXITED/WNOHANG/WNOWAIT subset",
    "kill": "process/group/session signalling subset",
    "sigaltstack": "real per-thread alternate stack: 24-byte stack_t, SS_DISABLE/SS_ONSTACK/SS_AUTODISARM, MINSIGSTKSZ=2048, EPERM while active; SA_ONSTACK delivery writes ucontext.uc_stack and rt_sigreturn restores it",
    "execveat": "dirfd-relative paths, AT_EMPTY_PATH (named descriptor; unlinked descriptor ENOENT because there is no inode-level exec), AT_SYMLINK_NOFOLLOW -> ELOOP; absolute flags-0 form shares the execve pipeline",
    "poll": "poll/ppoll/pselect6/select over pipes/sockets/tty/evdev/timerfd/signalfd",
    "select": "fd_set subset over the same pollable objects",
    "getrandom": "kernel CSPRNG; GRND_NONBLOCK handled; GRND_RANDOM treated as urandom",
    "memfd_create": "MFD_CLOEXEC/MFD_ALLOW_SEALING/MFD_EXEC/MFD_NOEXEC_SEAL; F_SEAL_SEAL/SHRINK/GROW/WRITE/FUTURE_WRITE/EXEC (MFD_NOEXEC_SEAL sets F_SEAL_EXEC at create and a PROT_EXEC mmap of a sealed object is EPERM); no MFD_HUGETLB",
    "fallocate": "FFS2/memfd: mode 0, PUNCH_HOLE|KEEP_SIZE, ZERO_RANGE, COLLAPSE_RANGE; zero-fill through VFS (no sparse dealloc); KEEP_SIZE within EOF only; INSERT/UNSHARE EOPNOTSUPP; pipe ESPIPE, non-regular ENODEV, read-only EBADF",
    "sendfile": "regular-file input to file/pipe/socket/memfd/console; explicit offsets, O_APPEND destination EINVAL, short counts never advance input past unwritten data; 64 MiB per call",
    "splice": "pipe<->file/memfd/socket, pipe<->pipe; same fd and non-pipe ends EINVAL; bounded kernel-buffer copy (4 KiB chunks, 64 MiB/call); pipe short write restores the tail; no zero-copy page handoff",
    "process_madvise": "pidfd target; remote WILLNEED/COLD/PAGEOUT; self full madvise set (MADV_REMOVE stays EINVAL); root for remote; 1024 iovecs",
    "pidfd_open": "Linux thread-group leaders only; no PIDFD_THREAD/PIDFD_NONBLOCK",
    "pidfd_send_signal": "flags 0; NULL or positive-si_code siginfo (payload ignored); kill permission; generation-guarded ESRCH",
    "pidfd_getfd": "non-pidfd EBADF; same-euid/root only; no ptrace/LSM/yama checks",
    "openat2": "full open_how validation; tracked component resolver implements NO_XDEV, NO_MAGICLINKS, NO_SYMLINKS, BENEATH and IN_ROOT; RESOLVE_CACHED accepted as a hint",
    "close_range": "CLOSE_RANGE_CLOEXEC/unshare subset",
    "bpf": "bounded eBPF subset: ARRAY/HASH maps with fd lifecycle, BPF_PROG_LOAD of SOCKET_FILTER, acyclic-CFG verifier (pointer/stack/map-value bounds, helper allowlist), interpreter, PROG_TEST_RUN, OBJ_GET_INFO_BY_FD, SO_ATTACH_BPF on UDP; no JIT/BTF/map-in-map/per-CPU/tracing/cgroup attach",
    "io_uring_setup": "bounded M1: 2..4096 SQ entries, SINGLE_MMAP SQ/CQ rings + SQE map, CQSIZE; no SQPOLL/IOPOLL/ATTACH_WQ/CLAMP",
    "io_uring_enter": "submit/getevents with back-pressure; EXT_ARG relative deadline (ETIME) + temporary 8-byte sigmask; no ABS_TIMER/EXT_ARG_REG, SQ_WAKEUP, taskrun or poll-update re-arming",
    "io_uring_register": "registered files/buffers and FILES_UPDATE/_UPDATE2 in-place slots; no eventfd/personality/restriction registration",
    "userfaultfd": "bounded missing mode: O_CLOEXEC/O_NONBLOCK, UFFDIO_API + THREAD_ID feature, anonymous-private register/unregister (register requires the whole range mapped; holes EINVAL, unregister tolerates holes), COPY/ZEROPAGE/WAKE, poll/read pagefault queue, munmap/mremap/brk/fork/exec cleanup; 16 objects x 64 ranges/events x 32 waiters; no WP/minor/poison/move/continue, fork/remap/remove/unmap events, shmem/hugetlb, kernel-fault interception or cross-mm copy",
    "mseal": "real per-VMA seal; EINVAL flags/alignment/len, ENOMEM hole, EPERM already-sealed; sealed ranges reject mprotect/munmap/mremap/MAP_FIXED and MADV_DONTNEED/FREE/REMOVE; fork inherits, exec drops",
    "map_shadow_stack": "EOPNOTSUPP: no CET user shadow stack (classified)",
    "futex_waitv": "1..128 U32 waiters, absolute timeout, PRIVATE ignored, returns woken index; 256-entry table",
    "futex_wake": "futex2 U32 + wake mask; returns woken count",
    "futex_wait": "futex2 U32 + mask bitset + absolute CLOCK_MONOTONIC/REALTIME timeout",
    "futex_requeue": "two futex_waitv entries, source cmpval, wake/requeue counts",
    "mount": "block-device mount(2) subset: FFS2/FAT32 source, MS_RDONLY or 0; no tmpfs/proc/bind/remount; non-initial namespaces use a private alias tree",
    "umount2": "flags 0 only; private namespaces may hide instead of detach while another namespace references the mount",
    "shmget": "64 segments, 16 MiB/segment, 64 MiB total; IPC_PRIVATE/CREAT/EXCL; SHM_HUGETLB ENOMEM; no IPC_INFO/SHM_INFO",
    "shmat": "real shared pages; SHM_RDONLY/RND/REMAP/EXEC; explicit address must be free; per-attach EINVAL",
    "shmdt": "exact attach address; decrements nattch and frees a removed segment at the last detach",
    "shmctl": "IPC_RMID/SET/STAT, SHM_STAT[_ANY], SHM_LOCK/UNLOCK no-op residency; IPC_INFO/SHM_INFO EINVAL",
    "semget": "64 sets, 64 semaphores/set; IPC_PRIVATE/CREAT/EXCL; existing-set growth EINVAL",
    "semop": "operation arrays up to 32, atomic rollback, IPC_NOWAIT, SEM_UNDO; blocking down/zero waits",
    "semctl": "IPC_RMID/SET/STAT, SEM_STAT[_ANY], GETPID/GETVAL/GETALL/GETNCNT/GETZCNT, SETVAL/SETALL; IPC_INFO/ SEM_INFO EINVAL",
    "semtimedop": "same as semop with a real PIT deadline; EAGAIN on timeout",
    "msgget": "64 queues, MSGMNB 16384 default; IPC_PRIVATE/CREAT/EXCL",
    "msgsnd": "MSGMAX 8192, positive mtype, blocking on a full byte queue; IPC_NOWAIT EAGAIN",
    "msgrcv": "msgtyp 0/positive/negative, MSG_EXCEPT/MSG_COPY/MSG_NOERROR, E2BIG before removal, blocking wake",
    "msgctl": "IPC_RMID/SET/STAT, MSG_STAT[_ANY]; q_qbytes capped at MSGMNB; IPC_INFO/MSG_INFO EINVAL",
    "mq_open": "64 named queues, name component <=64, maxmsg <=16, msgsize <=8192; memfd-backed descriptor",
    "mq_unlink": "removes the name; live descriptors keep the queue alive",
    "mq_timedsend": "priority/FIFO ordering, EMSGSIZE, EAGAIN, blocking ETIMEDOUT",
    "mq_timedreceive": "highest priority first, FIFO within priority, EMSGSIZE, EAGAIN, blocking ETIMEDOUT",
    "mq_notify": "SIGEV_SIGNAL/SIGEV_NONE one-shot on empty->nonempty; SIGEV_THREAD EINVAL; EBUSY",
    "mq_getsetattr": "mq_flags O_NONBLOCK per open descriptor; maxmsg/msgsize/curmsgs report",
    "unshare": "CLONE_NEWNS/NEWUTS/NEWPID/NEWIPC; no user/net/cgroup/time namespaces; CLONE_NEWPID affects children only",
    "setns": "root only; mount/UTS/IPC switch the caller, PID sets the child namespace; synthetic nsfs fds are a bounded static table",
    "sethostname": "UTS-namespace nodename, 0..64 bytes, root only; no /proc/sys/kernel/hostname",
    "setdomainname": "UTS-namespace domainname, 0..64 bytes, root only",
    "getpriority": "PRIO_PROCESS/PGRP/USER over the stored nice; nice maps to scheduler bucket via priority_for_nice (7..13), not full CFS weight",
    "setpriority": "PRIO_PROCESS/PGRP/USER sets nice and re-buckets a queued task via priority_for_nice (7..13); not full CFS weight",
    "sendmmsg": "sendmsg loop; partial-count and per-message lengths, no errqueue",
    "recvmmsg": "recvmsg loop with a poll deadline; no per-message timestamps",
    "timer_create": "bounded 16-slot process table; SIGEV_SIGNAL/SIGEV_NONE; no SIGEV_THREAD/THREAD_ID or siginfo sigev_value",
    "timer_settime": "relative/absolute, interval + overrun; clock ms resolution",
    "timer_gettime": "remaining time/interval; ms resolution",
    "timer_getoverrun": "expirations skipped while the signal was pending",
    "timer_delete": "process-owned; cleared on execve and leader reap",
    "alarm": "ITIMER_REAL seconds with ceil remaining time; 1 ms PIT resolution",
    "setitimer": "real ITIMER_REAL/VIRTUAL/PROF over PIT wall time and thread-group cpu_ticks; no siginfo overrun payload",
    "getitimer": "real remaining/interval for all three itimers; VIRTUAL/PROF use process CPU ticks",
    "times": "PIT uptime plus the real per-task user/system tick split; cutime/cstime accumulate at wait4",
    "getrusage": "real utime/stime from the per-task user/system tick split, maxrss from a page-table walk, minflt/majflt and nvcsw/nivcsw per task; RUSAGE_CHILDREN folds at wait4; ixrss/idrss/isrss/nswap/inblock/oublock/msgsnd/msgrcv/nsignals are zero (no such accounting)",
    "syslog": "READ/READ_ALL/READ_CLEAR over the 16 KiB console dmesg ring plus SIZE_UNREAD/SIZE_BUFFER; READ is non-blocking with a snapshot cursor; CLEAR and CONSOLE_* ENOSYS (the console ring has no clear/loglevel API); empty on a pure-serial boot",
    "uselib": "x86_64 syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "ustat": "live: decodes the 32-bit new_encode_dev st_dev, resolves it through the live mount table and fills f_tfree/f_tinode; EINVAL for an unknown device",
    "sysfs": "live: CONFIG_SYSFS_SYSCALL=y default; option 1/2/3 over the registered list (proc,tmpfs,devtmpfs,ferrumfs2,fat32,ext4,exfat,ntfs), unknown option/name/index EINVAL; proven by kexec_probe.c",
    "sched_get_priority_max": "real Linux policy ranges: FIFO/RR 99, OTHER/BATCH/IDLE/DEADLINE 0; unknown policy EINVAL",
    "sched_get_priority_min": "real Linux policy ranges: FIFO/RR 1, OTHER/BATCH/IDLE/DEADLINE 0; unknown policy EINVAL",
    "sched_rr_get_interval": "self/own thread group only; SCHED_OTHER tasks report a zero quantum; negative pid EINVAL, unknown pid ESRCH",
    "vhangup": "hangs up the caller's PTY controlling terminal (root only, deferred SIGHUP/SIGCONT); ENXIO without a controlling tty",
    "pivot_root": "live: requires CAP_SYS_ADMIN; new_root must be a live mount point and put_old a directory beneath it; grafts namespace aliases so the old root is reachable at put_old, remaps existing alias entries and updates the caller root/cwd plus same-namespace chroot roots; no VFS mount-tree object move",
    "_sysctl": "removed in Linux 5.5 and the syscall_64.tbl entry is literally sys_ni_syscall; ENOSYS",
    "adjtimex": "software NTP offset/frequency: ADJ_SETOFFSET steps, ADJ_OFFSET/adjtime slew at 500 ppm, status/error/TAI stored; no PLL, PPS, leap-second or tick reprogramming (rejected with EINVAL)",
    "chroot": "per-process lexical root with .. clamped at the root; does not change cwd; absolute symlink targets still resolve in the shared VFS (escape), unlike Linux",
    "acct": "live: BSD process accounting to a VFS file (root/CAP_SYS_PACCT, truncate on enable), 64-byte struct acct per process exit with real CPU/RSS/I/O/fault counters; AFORK/ACORE bits are not tracked",
    "settimeofday": "sets the CMOS/PIT wall-clock base plus a sub-second offset; timezone is stored/reported but not applied (no warp)",
    "swapon": "live: FFS2 swap file activation (header + 4 KiB slots, double activation EBUSY, root only); proven by tests/swap/swap_test.py",
    "swapoff": "live: swaps every entry back in, wipes all slots and retires the area (ENOMEM leaves it active); proven by tests/swap/swap_test.py",
    "reboot": "RESTART/RESTART2/POWER_OFF/HALT via ACPI/8042 (root, real sync first); KEXEC executes an armed kexec image; CAD policy and SW_SUSPEND remain ENOSYS",
    "iopl": "live: sets the saved user RFLAGS.IOPL (0..3), CAP_SYS_RAWIO for an increase; no per-port restriction at IOPL 3, as on Linux",
    "ioperm": "live: per-task 8193-byte I/O bitmap copied into the CPU TSS on context switch, 0=permit; CAP_SYS_RAWIO to enable; same 65536-port bound as Linux",
    "create_module": "ENOSYS: removed from Linux 2.6; x86_64 sys_ni_syscall",
    "get_kernel_syms": "ENOSYS: removed from Linux 2.6; x86_64 sys_ni_syscall",
    "query_module": "ENOSYS: x86_64 sys_ni_syscall (removed from Linux 5.10 on the architectures that had it)",
    "delete_module": "real unload: CAP_SYS_MODULE, module refcount from open device descriptors; busy -> EBUSY or EWOULDBLOCK with O_NONBLOCK; forced O_TRUNC unload EOPNOTSUPP",
    "finit_module": "real ET_REL load from an fd: CAP_SYS_MODULE, .modinfo name/vermagic, bounded export resolution, RX/RW+NX arena; IGNORE_MODVERSIONS accepted (no symbol CRCs), IGNORE_VERMAGIC live, compressed EOPNOTSUPP; exercised by make test-modules",
    "init_module": "real ET_REL load: CAP_SYS_MODULE, 1 MiB image bound, bounded export table, RX text / RW+NX data, fmod_init/fmod_exit; exercised by make test-modules",
    "quotactl": "real ABI validation: qcmd/type, Q_SYNC without a device, device resolution; every FFS2/FerrumFS/FAT32 superblock has no quota operations, so mounted devices return ENOSYS (the Linux no-s_qcop result, before the capability split); no on-disk quota tree",
    "quotactl_fd": "EBADF/EINVAL validation then ENOSYS: no FerrumOS superblock has quota operations; no on-disk quota tree",
    "nfsservctl": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "getpmsg": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "putpmsg": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "afs_syscall": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "tuxcall": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "security": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "clock_settime": "CLOCK_REALTIME only (root), 1 ms CMOS/PIT base plus a sub-second offset; other clocks EINVAL",
    "vserver": "syscall_64.tbl has no entry (sys_ni_syscall); ENOSYS",
    "kexec_load": "live handover: one kexec_segment carrying a FerrumOS ELF64 ET_EXEC kernel (entry 0x01000000, span <= 31 MiB), CAP_SYS_BOOT, staged at 48 MiB; reboot(LINUX_REBOOT_CMD_KEXEC) quiesces APs/PCI DMA, installs a private identity map/GDT/IDT, copies to 16 MiB and jumps with a staged BootInfo; raw multi-segment/bzImage forms ENOEXEC; proven by kexec_probe.c",
    "kexec_file_load": "live handover from a read-only fd: same validated ELF shape as kexec_load, flags UNLOAD/NO_INITRAMFS, no cmdline or separate initrd (EINVAL/EOPNOTSUPP); proven by kexec_probe.c",
    "ioprio_set": "real per-thread class/level with Linux validation (NONE/BE/IDLE, RT root-only); stored state only, no block I/O scheduler weighting; not inherited by fork",
    "ioprio_get": "raw PROCESS value plus best effective PGRP/USER value derived from nice; stored state only",
    "mbind": "single-node model: policy/mode/node-mask validation, MPOL_MF_* flags, MOVE_ALL needs CAP_SYS_NICE; binding to node 0 is a no-op (every page is there)",
    "set_mempolicy": "single-node model: stores the policy per address space (shared by threads, copied by fork); known MPOL_* modes, node masks naming any node but 0 are EINVAL",
    "get_mempolicy": "single-node model: returns the stored mode/mask, MPOL_F_NODE|MPOL_F_ADDR reports node 0 for a mapped address (EFAULT otherwise), MPOL_F_MEMS_ALLOWED is {0}",
    "migrate_pages": "single-node model: validates pid/masks and CAP_SYS_NICE for another process; returns 0 (nothing can be off node 0)",
    "move_pages": "single-node model: per-page status -ENOENT for an unmapped address and -EINVAL for a node but 0; validates flags/pid and CAP_SYS_NICE for another process",
    "set_mempolicy_home_node": "single-node model: flags/alignment/length validation, CAP_SYS_NICE, home node 0 accepted; other nodes EINVAL",
    "clock_adjtime": "CLOCK_REALTIME uses the shared timex state; other known clocks EOPNOTSUPP, unknown EINVAL",
    "fsopen": "bounded context for ffs2/fat32/ext4/exfat/ntfs; CAP_SYS_ADMIN; FSOPEN_CLOEXEC; unknown type ENODEV",
    "fsconfig": "source= plus ro/nosuid/noexec flags, FSCONFIG_CMD_CREATE/CREATE_EXCL validates the block volume and on-disk format; SET_BINARY/PATH/FD and RECONFIGURE EOPNOTSUPP; parameters refused after CREATE (EBUSY)",
    "fsmount": "creates a real detached mount object from a CREATED context (single use, FSMOUNT_CLOEXEC + RDONLY/NOSUID/NOEXEC); handle closes destroy it unless move_mount attaches it",
    "fspick": "live: returns a generation-tagged handle for the mount owning a path (AT_EMPTY_PATH supported); consumed by mount_setattr",
    "open_tree_attr": "non-CLONE open_tree plus the same atomically validated mount_attr rules as mount_setattr (RDONLY/NOSUID/NOEXEC); NULL attr is open_tree; CLONE remains EOPNOTSUPP",
    "file_getattr": "full file_attr size/flags/path validation and AT_EMPTY_PATH/AT_SYMLINK_NOFOLLOW; reports a zeroed FILE_ATTR_SIZE_VER0 because no inode attribute is set (not a capability claim)",
    "file_setattr": "same ABI validation; an all-zero request is a no-op and any non-zero xflag/extsize/projid/cowextsize is EOPNOTSUPP",
    "listns": "Linux ns_id_req size/spare/type/pagination rules; enumerates live mount/UTS/PID/IPC records by kind-tagged ID; non-root sees only its current namespaces; no user namespace, so any other user_ns_id is EINVAL",
    "rseq_slice_yield": "returns 0: rseq slice extension is not implemented, so no slice was ever granted (the Linux answer for that state)",
    "fchroot": "CAP_SYS_CHROOT, flags 0, live VFS directory fd, no pathname re-resolution; the same lexical-root limitation as chroot remains",
    "open_tree": "live subset: returns a generation-tagged mount handle; OPEN_TREE_CLONE is EOPNOTSUPP; fsmount is the detached-object constructor",
    "move_mount": "publishes a detached fsmount object at an empty directory (initial mount namespace); live-mount moves and path sources remain EOPNOTSUPP because the VFS has no mount-tree move",
    "mount_setattr": "live subset: RDONLY/NOSUID/NOEXEC changes are enforced by the VFS, AT_RECURSIVE walks child mounts; NODEV/NOATIME/STRICTATIME/NODIRATIME/IDMAP, propagation and userns_fd are EOPNOTSUPP",
    "statmount": "bounded inquiry over the real mount table: unique slot IDs, parent chain, sb basic flags, fs_type/mnt_root/mnt_point strings, private-namespace path translation; no propagation groups or mnt_ns_id",
    "listmount": "bounded inquiry over the real mount table in ID order with LSMT_ROOT and resume-after-param; no mnt_ns_id/NSFS handle",
    "pause": "blocks until a handled/stop/fatal signal; ignored signals do not wake; EINTR",
    "tee": "pipe->pipe only; the defined splice hint bits (0x1..0x8, including SPLICE_F_MOVE/MORE/GIFT) are accepted and only undefined bits are EINVAL; SPLICE_F_NONBLOCK is the one that changes behaviour (EAGAIN on an empty source); bounded read/write-back preserves source order",
    "vmsplice": "pipe copy from user; the defined splice hint bits (0x1..0x8) are accepted and ignored, undefined bits EINVAL; no zero-copy",
    "copy_file_range": "regular files/memfd, explicit or NULL offsets; Linux 5.19+ same-filesystem rule: a cross-filesystem or memfd<->file copy is EXDEV (memfd->memfd stays in one object class); same-object overlap EINVAL, O_APPEND destination EINVAL, 64 MiB/call; bounded copy, no reflink",
    "preadv": "positioned vectored read over regular/memfd//proc files; ESPIPE otherwise",
    "pwritev": "positioned vectored write (FFS2 native at-offset path, FFS1/FAT32 RMW fallback)",
    "preadv2": "same as preadv; RWF_* bits accepted as buffered-I/O hints",
    "pwritev2": "RWF_APPEND/DSYNC/SYNC honored; other RWF bits accepted as buffered hints",
    "statfs": "VFS/memfs/FFS/FAT32 subset",
    "fstatfs": "VFS/memfs/FFS/FAT32 subset",
    "syncfs": "syncs the file's mount",
    "mknod": "S_IFREG creates a file; device/FIFO/socket nodes EPERM (no special VFS inode types)",
    "mknodat": "same as mknod; AT_FDCWD/dirfd paths; no flags argument",
    "utimes": "timeval[2] (usec validated, truncated to seconds); NULL -> now; legacy write-permission rule",
    "utime": "NULL times sets both timestamps to now (Linux's utime(2) rule); otherwise a 16-byte timeval[2] at second precision",
    "futimesat": "path or fd form; NULL path with AT_FDCWD EFAULT; non-file fd EINVAL",
    "epoll_ctl_old": "removed from Linux; syscall_64.tbl has no entry; ENOSYS",
    "epoll_wait_old": "removed from Linux; syscall_64.tbl has no entry; ENOSYS",
    "lookup_dcookie": "live pre-6.7 ABI (Linux 6.7 removed the number): CAP_SYS_ADMIN/EPERM, 64-entry node+generation registry, current path via vfs::path_string, unknown cookie EINVAL, short buffer ERANGE, bad pointer EFAULT; opaque monotonic ids, never kernel pointers; producer is the kernel `dcookie add` shell command; proven by kexec_probe.c",
    "uretprobe": "ENOSYS, the CONFIG_UPROBES=n answer: Linux 6.11 added 335 as a no-argument syscall accepted only from the kernel-installed uretprobe trampoline (a normal call raises SIGILL); the 6.1-era table this kernel reports has no number 335 at all. No uprobes infrastructure exists here; proven by enosys_probe.c",
    "uprobe": "ENOSYS, the CONFIG_UPROBES=n answer: Linux 6.18 added 336, accepted only from the uprobe trampoline (a normal call is -EPROTO); this kernel has no uprobes/trampoline mapping; proven by enosys_probe.c",
    "fanotify_init": "notification class only (FAN_CLASS_NOTIF/CLOEXEC/NONBLOCK/REPORT_TID); content/pre-content classes EOPNOTSUPP (no permission event delivery and no fake gate); FID/name/PIDFD report modes, UNLIMITED_QUEUE/MARKS and ENABLE_AUDIT EOPNOTSUPP; 32 fixed groups",
    "fanotify_mark": "inode and FAN_MARK_MOUNT marks, ADD/REMOVE/FLUSH, DONT_FOLLOW/ONLYDIR/ignored masks; FAN_ACCESS/MODIFY/OPEN/CLOSE_WRITE/CLOSE_NOWRITE plus FAN_ONDIR/FAN_EVENT_ON_CHILD; other valid event bits EOPNOTSUPP; FAN_MARK_FILESYSTEM EOPNOTSUPP; 256 marks",
    "io_setup": "bounded 4 contexts x 256 events; larger EAGAIN; per-mm ownership",
    "io_destroy": "context id/generation validation; EINVAL after destroy",
    "io_getevents": "real completion queue with min_nr/timeout/signal; no mmap ring",
    "io_submit": "synchronous PREAD/PWRITE/PREADV/PWRITEV; per-iocb events; buffer EFAULT in event",
    "io_cancel": "always EINVAL: submitted ops complete before io_submit returns",
    "io_pgetevents": "io_getevents; sigmask accepted and ignored",

    "sync": "syncs every mounted filesystem",
    "fsync": "file/FFS/FAT32 flush",
    "fdatasync": "alias of fsync on FerrumOS",
    "truncate": "path truncate; shares ftruncate mount semantics (EFBIG/ENOSPC)",
    "creat": "open(O_CREAT|O_WRONLY|O_TRUNC, mode)",
    "getdents": "legacy linux_dirent layout incl. d_type in the last record byte; VFS and /proc",
    "epoll_create": "size>0 validated, then epoll_create1(0)",
    "eventfd": "alias of eventfd2 with flags 0",
    "dup2": "implemented; dup3 carries CLOEXEC",
    "getuid": "classic DAC credentials; capability sets exist but do not gate getuid",
    "setuid": "classic DAC set-ID rules (thread-group broadcast); capability sets are reconciled on the euid transition, no securebits/KEEPCAPS",
    "capget": "v1/v2/v3 headers; five real per-thread sets over the 41 Linux caps; self/same-uid/root target; ESRCH/EPERM/EFAULT",
    "capset": "real transition rules (E subset P, inheritable growth, CAP_SETPCAP); caller thread only",
    "tkill": "thread-directed send; SI_TKILL; shared process-wide siginfo queue",
    "rt_sigtimedwait": "bounded siginfo queue; relative timeout; EAGAIN/EINTR",
    "rt_sigsuspend": "temporary mask, EINTR; handler sees the restored mask (no restart block)",
    "rt_sigpending": "pending & blocked, sigsetsize 0..8",
    "rt_sigqueueinfo": "128-byte SI_QUEUE/SI_USER payload, permission checks, 64-entry queue",
    "rt_tgsigqueueinfo": "tgid/tid validated; shared process queue; 128-byte payload",
    "sigsuspend": "not implemented",
    "sigpending": "not implemented",
    "process_vm_readv": "same-mm bypass, else same-uid/gid-family incl. fsuid/fsgid or root + dumpable target; PID-namespace pid, negative EINVAL/0 ESRCH; iovcnt<=1024, 64 MiB/call, allocation-free walk, partial counts; no yama/LSM/ptrace stop",
    "process_vm_writev": "same-mm bypass, else same-uid/gid-family incl. fsuid/fsgid or root + dumpable target; PID-namespace pid, negative EINVAL/0 ESRCH; iovcnt<=1024, 64 MiB/call, allocation-free walk, partial counts; no yama/LSM/ptrace stop",
    "ptrace": "TRACEME/ATTACH/CONT/SYSCALL/KILL/DETACH, peek/poke, GETREGS/SETREGS, GETSIGINFO, TRACESYSGOOD/EXEC/EXITKILL; no SEIZE/INTERRUPT/single-step/FPU/regset/fork-autoattach",
    "perf_event_open": "bounded counting-only perf: software task/cpu-clock, page faults/minor/major, context switches and migrations from real task/per-CPU accounting; per-task/per-CPU targets, groups, inherit shadows, PERF_FORMAT_* and ENABLE/DISABLE/RESET/PERIOD/ID ioctls; sampling rings refused with mmap EOPNOTSUPP; architectural PMU required for hardware/raw events (CPUID 0xA + fixed-counter self-test; QEMU TCG -> ENOENT); no tracepoints/breakpoints/BPF-output/cgroup-switch, no hardware inheritance and no PMU validation on this host",
    "kcmp": "FILE/FILES/VM/SIGHAND/FS/IO/SYSVSEM/EPOLL_TFD; same-uid/root; FS/IO return 3 (no ordering)",
    "mbind": "not implemented (single NUMA node model)",
    "set_mempolicy": "not implemented",
    "get_mempolicy": "not implemented",
    "move_pages": "not implemented",
    "migrate_pages": "not implemented",
    "set_mempolicy_home_node": "not implemented",
    "pkey_mprotect": "live: CPUID/CR4.PKE-gated PKU; per-mm key bitmap, per-thread PKRU saved by context switch, PTE key bits; ENOSYS only without PKU",
    "pkey_alloc": "live: keys 1..15, flags/rights validation, ENOSPC exhaustion; CPUID-gated ENOSYS without PKU",
    "pkey_free": "live: EINVAL for key 0/unallocated; CPUID-gated ENOSYS without PKU",
    "memfd_secret": "live: boot-reserved 8 MiB pool removed from the direct map, lazy pages, ftruncate/read/write/MAP_SHARED, VM_DONTCOPY, O_CLOEXEC",
    "landlock_create_ruleset": "live: ABI v2 rulesets, path-beneath fs rules, path/access validation; net/scoped/quiet rejected",
    "landlock_add_rule": "live: LANDLOCK_RULE_PATH_BENEATH with O_PATH directory parent; ENOMSG empty rule, EINVAL unhandled bits",
    "landlock_restrict_self": "live: immutable per-thread domain layers, no_new_privs gate, fork/exec inheritance, VFS read/write/execute/remove/make/refer/truncate checks",
    "lsm_get_self_attr": "live: empty attribute registry; validates attr/flags/size and reports ENODATA (documented no-provider answer)",
    "lsm_set_self_attr": "live: lsm_ctx/v1 validation then EOPNOTSUPP (no module accepts attributes)",
    "lsm_list_modules": "live: empty active-module list with Linux size-pointer semantics (0 modules, size written back)",
    "cachestat": "nr_cache live from the page cache (1 GiB scan cap); dirty/writeback/evicted counters 0; memfd 0",
    "fadvise64": "accepted as a no-op",
    "readahead": "page-cache prefetch (4 MiB cap) for cacheable files; memfd no-op; pipe EINVAL",
    "sync_file_range": "flags validated; WRITE flushes dirty cache pages in range clamped to EOF; WAIT_* implicit",
    "remap_file_pages": "deprecated unmap+remap emulation for MAP_SHARED file VMAs; pgoff past EOF zero-fills",
    "name_to_handle_at": "EOPNOTSUPP (no exportfs/fh encoder); path/flag/pointer errors real",
    "open_by_handle_at": "EOPNOTSUPP after EBADF/EPERM/EINVAL checks; no fh decoder",
}

# Process-control notes added with the signal-queue/ptrace merge.
NOTES.update({
    "set_robust_list": "24-byte x86_64 head stored per task; threaded exits mark FUTEX_OWNER_DIED",
    "get_robust_list": "per-task head + 24-byte length; same-uid/root permission",
    "sched_setattr": "sched_attr v0/v1 size/flags/policy validation; OTHER/BATCH/IDLE stored and re-bucketed; FIFO/RR/DEADLINE EPERM; UTIL_CLAMP_MIN/MAX stored per task (read back by getattr) with Linux's 1024 bound and min>max EINVAL; no capacity controller",
    "sched_getattr": "size min(request,56); policy/nice/flags + real stored util_min/util_max (default 0/1024); no RT",
    "personality": "stored per task and returned; no i386 exec switch; not inherited by fork",
    "restart_syscall": "returns EINTR; no restart blocks or SA_RESTART",
    "process_mrelease": "SIGKILLed zombie only; drops user pages, keeps VMAs/page tables until reap",
    "modify_ldt": "live: per-task bounded LDT (max 8192 descriptors, lazy kmalloc), GDT LDT descriptor reloaded on switch, read/write/read_default and entry_number=-1 allocation; no i386 compat mode",
    "set_thread_area": "ENOSYS: syscall_64.tbl has no entry; the ABI is i386-only (sys_ni_syscall on x86_64)",
    "get_thread_area": "ENOSYS: syscall_64.tbl has no entry; the ABI is i386-only (sys_ni_syscall on x86_64)",
})


# Libc wrapper names whose source-level reference in a probe is meaningful
# evidence even though the call is not written as a raw SYS_<name>.  Keep this
# list to names that unambiguously mean the Linux syscall entry (not English
# words such as "read" or "open").
LIBC_NAMES = {
    "access", "arch_prctl", "bind", "brk", "clock_gettime", "clock_nanosleep",
    "clone", "close", "connect", "dup", "dup2", "dup3", "epoll_create1",
    "epoll_ctl", "epoll_wait", "eventfd", "execve", "faccessat", "fchmodat",
    "fcntl", "fstat", "fstatfs", "fsync", "ftruncate", "futex", "getcwd",
    "getdents64", "getegid", "geteuid", "getgid", "getpeername", "getpid",
    "getppid", "getrandom", "getresgid", "getresuid", "getrusage",
    "getsockname",
    "getsockopt", "gettid", "getuid", "ioctl", "kill", "lseek", "lstat",
    "madvise", "memfd_create", "mkdir", "mmap", "mprotect", "munmap",
    "newfstatat", "openat", "pipe2", "poll", "prctl", "pread64", "pwrite64",
    "read", "readlink", "recvfrom", "recvmsg", "rename", "rmdir",
    "rt_sigaction", "rt_sigprocmask", "rseq", "sched_getaffinity",
    "sched_getparam", "sched_getscheduler", "sched_setaffinity",
    "sched_setparam", "sched_setscheduler", "sched_yield", "select",
    "seccomp", "sendfile", "sendmsg", "sendto", "setsockopt", "shutdown",
    "semctl", "semget", "semop", "semtimedop", "shmat", "shmctl", "shmdt",
    "shmget", "msgctl", "msgget", "msgrcv", "msgsnd", "mq_getsetattr",
    "mq_notify", "mq_open", "mq_timedreceive", "mq_timedsend", "mq_unlink",
    "sigaltstack", "signalfd", "socket", "socketpair", "stat", "statfs",
    "statx", "symlink", "sysinfo", "time", "timerfd_create", "umask",
    "uname", "unlink", "wait4", "waitid", "write", "writev",
}


def parse_table():
    text = open(NUMBERS).read()
    rows = []
    for m in re.finditer(r'sc!\((\d+),\s*"([^"]+)",\s*(\d+)\)', text):
        rows.append((int(m.group(1)), m.group(2), int(m.group(3))))
    return rows


def parse_dispatch():
    text = open(LINUX).read()
    start = text.index('pub extern "C" fn linux_syscall_dispatch')
    body = text[start:]
    arms = {}
    for m in re.finditer(r'^\s{8}([\d\s|]+)=>\s*([^\n]+)', body, re.M):
        expr = m.group(2).strip()
        for p in m.group(1).split("|"):
            p = p.strip()
            if p.isdigit():
                arms[int(p)] = expr
    return arms


def normalise(expr):
    expr = expr.split("//")[0].strip().rstrip(",").strip()
    if expr.startswith("ENOSYS") or expr == "ENOSYS as i64":
        return "ENOSYS"
    return expr


def direct_probes():
    """Map syscall name -> sorted list of test files with a direct reference."""
    refs = {}
    number_to_name = {nr: name for nr, name, _ in parse_table()}
    for fn in sorted(os.listdir(TESTS)):
        if not fn.endswith(".c"):
            continue
        text = open(os.path.join(TESTS, fn), errors="replace").read()
        for m in re.finditer(r"\bSYS_([a-z0-9_]+)\b", text):
            name = m.group(1)
            if name in number_to_name.values():
                refs.setdefault(name, set()).add(fn)
        for m in re.finditer(r"\bsyscall\s*\(\s*(\d+)\b", text):
            nr = int(m.group(1))
            if nr in number_to_name:
                refs.setdefault(number_to_name[nr], set()).add(fn)
        # Explicit "#define SYS_<name> <nr>" aliases are handled by the SYS_
        # regex above; numeric literals are handled by the syscall regex.
        for name in LIBC_NAMES:
            if re.search(r"\b" + re.escape(name) + r"\s*\(", text):
                refs.setdefault(name, set()).add(fn)
    return {k: sorted(v) for k, v in refs.items()}


def required_set():
    path = os.path.join(TESTS, "required-syscalls.txt")
    return {line.strip() for line in open(path) if line.strip()}


def missing_live_probes():
    """Live dispatch rows without any direct probe reference.

    A live arm with no caller is an untested contract.  `--check` treats one
    as stale so a new handler cannot land without evidence.
    """
    table = parse_table()
    arms = parse_dispatch()
    probes = direct_probes()
    out = []
    for nr, name, _ in table:
        expr = arms.get(nr)
        if expr is None or normalise(expr) == "ENOSYS":
            continue
        if name not in probes:
            out.append((nr, name))
    return out


def build():
    table = parse_table()
    arms = parse_dispatch()
    probes = direct_probes()
    required = required_set()
    lines = [
        "# FerrumOS Linux x86_64 syscall matrix (generated by syscall_matrix.py)",
        "# columns: nr\tname\tnargs\tdispatch\thandler\tprobe\tevidence\tnotes",
    ]
    live = enosys = tested = 0
    for nr, name, nargs in table:
        expr = arms.get(nr)
        if expr is None:
            dispatch = "ENOSYS"
            handler = "-"
            enosys += 1
        else:
            handler = normalise(expr)
            dispatch = "ENOSYS" if handler == "ENOSYS" else "live"
            if dispatch == "live":
                live += 1
            else:
                enosys += 1
        files = probes.get(name, [])
        if files:
            tested += 1
        evidence_parts = []
        if files:
            evidence_parts.append("direct:" + ",".join(files))
        if name in required:
            evidence_parts.append("required-headless")
        evidence = ";".join(evidence_parts) if evidence_parts else "-"
        row = (
            f"{nr}\t{name}\t{nargs}\t{dispatch}\t{handler}\t"
            f"{','.join(files) if files else '-'}\t{evidence}"
        )
        note = NOTES.get(name, "")
        if note:
            row += "\t" + note
        lines.append(row)
    summary = (
        f"# summary: {len(table)} table entries, {live} live, {enosys} ENOSYS, "
        f"{tested} with a direct probe reference, {len(required)} required-headless calls"
    )
    lines.insert(1, summary)
    return "\n".join(lines) + "\n"


def main() -> int:
    data = build()
    if "--stdout" in sys.argv:
        sys.stdout.write(data)
        return 0
    if "--check" in sys.argv:
        try:
            current = open(OUT).read()
        except FileNotFoundError:
            print(f"missing {OUT}; run syscall_matrix.py")
            return 1
        if current != data:
            print(f"stale {OUT}; regenerate it with syscall_matrix.py")
            return 1
        missing = missing_live_probes()
        if missing:
            print("live dispatch rows without a direct probe: " +
                  ", ".join(f"{nr} {name}" for nr, name in missing))
            return 1
        print(f"syscall matrix is current ({OUT})")
        return 0
    missing = missing_live_probes()
    if missing:
        print("warning: live dispatch rows without a direct probe: " +
              ", ".join(f"{nr} {name}" for nr, name in missing),
              file=sys.stderr)
    with open(OUT, "w") as f:
        f.write(data)
    print(f"wrote {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
