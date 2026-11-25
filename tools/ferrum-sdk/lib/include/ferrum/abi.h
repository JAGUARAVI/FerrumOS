/* FerrumOS native ABI definitions for the SDK.
 *
 * Every number here mirrors `user/userlib.rs` (the in-tree native runtime) and
 * `kernel/src/syscall.rs` (the live dispatcher).  These are the *native* ABI
 * numbers: they are not Linux numbers, and a native task that issues a Linux
 * number gets ENOSYS from the kernel ABI gate.  Keep this file in sync with
 * `docs/SYSCALL_ABI.md`.
 *
 * The SDK never links a Linux libc, an interpreter or a dynamic object; all
 * calls below are executed by the `syscall` instruction with the native
 * argument registers.
 */
#ifndef FERRUM_ABI_H
#define FERRUM_ABI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* ------------------------------------------------------------------ */
/* Syscall vector (native ABI v2)                                     */
/* ------------------------------------------------------------------ */

#define FERRUM_SYS_EXIT            0
#define FERRUM_SYS_WRITE           1
#define FERRUM_SYS_READ            2
#define FERRUM_SYS_GETPID          3
#define FERRUM_SYS_YIELD           4
#define FERRUM_SYS_SLEEP           5
#define FERRUM_SYS_UPTIME          6
#define FERRUM_SYS_BRK             7
#define FERRUM_SYS_OPEN            8
#define FERRUM_SYS_CLOSE           9
#define FERRUM_SYS_TICKS          10
#define FERRUM_SYS_GETPPID        11
#define FERRUM_SYS_UNAME          12
#define FERRUM_SYS_KILL           13
#define FERRUM_SYS_WAIT           14
#define FERRUM_SYS_SPAWN          15
#define FERRUM_SYS_READDIR        16
#define FERRUM_SYS_STAT           17
#define FERRUM_SYS_TIME           18
#define FERRUM_SYS_INFO           19
#define FERRUM_SYS_FB_INFO        20
#define FERRUM_SYS_FB_MAP         21
#define FERRUM_SYS_INPUT          22
#define FERRUM_SYS_MMAP           23
#define FERRUM_SYS_MUNMAP         24
#define FERRUM_SYS_PIPE           25
#define FERRUM_SYS_RANDOM         26
#define FERRUM_SYS_GUI            27
#define FERRUM_SYS_PS             28
#define FERRUM_SYS_MKDIR          29
#define FERRUM_SYS_UNLINK         30
#define FERRUM_SYS_WRITE_FILE     31
#define FERRUM_SYS_SHUTDOWN       32
#define FERRUM_SYS_SOCKET         33
#define FERRUM_SYS_CONNECT        34
#define FERRUM_SYS_SEND           35
#define FERRUM_SYS_RECV           36
#define FERRUM_SYS_RESOLVE        37
#define FERRUM_SYS_NETINFO        38
#define FERRUM_SYS_MOUNT          39
#define FERRUM_SYS_UMOUNT         40
#define FERRUM_SYS_MOUNTS         41
#define FERRUM_SYS_RENAME         42
#define FERRUM_SYS_CLIPBOARD_SET  43
#define FERRUM_SYS_CLIPBOARD_GET  44
#define FERRUM_SYS_LSEEK          45
#define FERRUM_SYS_FSTAT          46
#define FERRUM_SYS_FTRUNCATE      47
#define FERRUM_SYS_RMDIR          48
#define FERRUM_SYS_CHMOD          49
#define FERRUM_SYS_CHOWN          50
#define FERRUM_SYS_LINK           51
#define FERRUM_SYS_SYMLINK        52
#define FERRUM_SYS_READLINK       53
#define FERRUM_SYS_DUP2           54
#define FERRUM_SYS_SPAWN_EX       55
#define FERRUM_SYS_EXEC           56
#define FERRUM_SYS_SPAWN_LINUX    57
#define FERRUM_SYS_IOCTL          58
#define FERRUM_SYS_SETSID         59
#define FERRUM_SYS_GETPGRP        60
#define FERRUM_SYS_GETSID         61
#define FERRUM_SYS_SIGACTION      62
#define FERRUM_SYS_SIGRETURN      63
#define FERRUM_SYS_SIGPROCMASK    64
#define FERRUM_SYS_WAIT_STATUS    65
#define FERRUM_SYS_SETPGID        67
/* 68..73: native socket/pipe extensions (see user/userlib.rs). */
#define FERRUM_SYS_MEMFD_CREATE   74
#define FERRUM_SYS_MMAP_FD        75
#define FERRUM_SYS_SENDFILE       76
#define FERRUM_SYS_CLOCK_GETTIME  77
/* 78..83: native fd/poll extensions. */
#define FERRUM_SYS_THREAD_CREATE  84
#define FERRUM_SYS_THREAD_JOIN    85
#define FERRUM_SYS_THREAD_DETACH  86
#define FERRUM_SYS_FORK           87
#define FERRUM_SYS_THREAD_EXIT    91
#define FERRUM_SYS_FUTEX          92
#define FERRUM_SYS_MPROTECT       94
#define FERRUM_SYS_THREAD_JOIN_TIMEOUT 97
#define FERRUM_SYS_CRED           98
#define FERRUM_SYS_SESSION        99
#define FERRUM_SYS_AUDIT         100
#define FERRUM_SYS_PEERCRED      101
#define FERRUM_SYS_NETCTL        102
#define FERRUM_SYS_HOSTNAME      103
#define FERRUM_SYS_STAT_META     105

/* ------------------------------------------------------------------ */
/* Error numbers                                                      */
/* ------------------------------------------------------------------ */
/*
 * The native ABI has a compact errno space.  Filesystem and mount paths also
 * return the shared VFS's Linux-style codes (EIO/EBUSY/EEXIST/ENOSPC/EROFS/
 * ENAMETOOLONG/ENOTEMPTY/EOPNOTSUPP); this overlap is documented in
 * docs/SYSCALL_ABI.md and reproduced verbatim below.  `errno` in the SDK is
 * the negated native return value.
 */
#define FERRUM_EINVAL     1
#define FERRUM_ENOMEM     2
#define FERRUM_ENOENT     3
#define FERRUM_EBADF      4
#define FERRUM_EFAULT     5
#define FERRUM_EAGAIN     6
#define FERRUM_EINTR      7
#define FERRUM_ENOSYS     8
#define FERRUM_EEXIST     9
#define FERRUM_EACCES     13
#define FERRUM_ENODEV     19
#define FERRUM_ENOTDIR    20
#define FERRUM_EISDIR     21
#define FERRUM_ENOTTY     25
#define FERRUM_ESPIPE     29
#define FERRUM_ELOOP      40
#define FERRUM_ENETDOWN   41
/* VFS/mount codes returned by the shared filesystem layer. */
#define FERRUM_EIO        5
#define FERRUM_EBUSY      16
#define FERRUM_ENOSPC     28
#define FERRUM_EROFS      30
#define FERRUM_ENAMETOOLONG 36
#define FERRUM_ENOTEMPTY  39
#define FERRUM_EOPNOTSUPP 95

/* ------------------------------------------------------------------ */
/* open(2) flags (native values, Linux-compatible numbers)            */
/* ------------------------------------------------------------------ */
#define FERRUM_O_RDONLY    0
#define FERRUM_O_WRONLY    01
#define FERRUM_O_RDWR      02
#define FERRUM_O_ACCMODE   03
#define FERRUM_O_CREAT     0100
#define FERRUM_O_NOCTTY    0400
#define FERRUM_O_TRUNC     01000
#define FERRUM_O_APPEND    02000
#define FERRUM_O_NONBLOCK  04000
#define FERRUM_O_DIRECTORY 040000
#define FERRUM_O_NOFOLLOW  0100000
#define FERRUM_O_CLOEXEC   02000000

/* lseek(2) whence */
#define FERRUM_SEEK_SET 0
#define FERRUM_SEEK_CUR 1
#define FERRUM_SEEK_END 2

/*
 * Native SYS_MMAP protection bits.  NOTE: the native kernel contract
 * predates POSIX PROT_*: bit 0 makes the mapping writable and bit 1 makes it
 * executable.  Do not pass Linux PROT_READ|PROT_WRITE (3) expecting a plain
 * data mapping -- that requests RWX.  SDK callers should use
 * FERRUM_MMAP_WRITE for data and FERRUM_MMAP_EXEC only for code.
 */
#define FERRUM_MMAP_WRITE 0x1
#define FERRUM_MMAP_EXEC  0x2

/* Clock ids accepted by SYS_CLOCK_GETTIME (77). */
#define FERRUM_CLOCK_REALTIME  0
#define FERRUM_CLOCK_MONOTONIC 1

/* ------------------------------------------------------------------ */
/* Wire structures (repr C, mirrored from user/userlib.rs)            */
/* ------------------------------------------------------------------ */

struct ferrum_fsstat {
    uint64_t size;
    uint32_t kind; /* 0 file, 1 dir, 2 device */
    uint32_t _pad;
};

/* SYS_STAT_META (105) request/response.  The caller initialises
 * version/total_size; the kernel validates them. */
struct ferrum_fsmeta {
    uint32_t version;
    uint32_t total_size;
    uint64_t ino;
    uint64_t size;
    uint64_t atime; /* ns since the Unix epoch, 0 when unknown */
    uint64_t mtime;
    uint64_t ctime;
    uint32_t mode;
    uint32_t uid;
    uint32_t gid;
    uint32_t nlink;
    uint32_t blocks;
    uint32_t kind; /* 0 file, 1 dir, 2 symlink, 3 char device */
    uint32_t flags;
};

#define FERRUM_STAT_META_VERSION 1

struct ferrum_dirent {
    char name[64];
    uint8_t kind; /* 1 = directory */
    uint8_t _pad[7];
    uint64_t size;
};

struct ferrum_sysinfo {
    uint64_t uptime_ms;
    uint64_t total_mem;
    uint64_t free_mem;
    uint64_t used_mem;
    uint64_t tsc_hz;
    uint32_t cpu_count;
    uint32_t tasks;
    uint32_t fb_width;
    uint32_t fb_height;
    uint32_t fb_pitch;
    uint32_t fb_bpp;
    uint32_t gui;
    uint32_t _pad;
};

struct ferrum_timespec {
    int64_t tv_sec;
    int64_t tv_nsec;
};

/* One `(pointer, length)` string in a SYS_EXEC/SYS_SPAWN_EX request. */
struct ferrum_string {
    uint64_t ptr;
    uint64_t len;
};

/* SYS_EXEC (56).  Strings need no NUL; the kernel copies exactly len bytes. */
struct ferrum_execreq {
    uint64_t path_ptr;
    uint64_t path_len;
    uint64_t argv_ptr;
    uint64_t argc;
    uint64_t envp_ptr;
    uint64_t envc;
    uint32_t flags;
    uint32_t _pad;
};

#define FERRUM_EXEC_MAX_STRINGS 64
#define FERRUM_EXEC_MAX_STRING_LEN 4096

/* ------------------------------------------------------------------ */
/* Raw syscall entry                                                  */
/* ------------------------------------------------------------------ */
/*
 * ABI v2: number in RAX, arguments in RDI/RSI/RDX/R10/R8/R9, result in RAX;
 * RCX and R11 are clobbered by the `syscall` instruction.  The kernel never
 * returns a positive errno; failures are small negative values.
 */
long ferrum_syscall0(long nr);
long ferrum_syscall1(long nr, long a1);
long ferrum_syscall2(long nr, long a1, long a2);
long ferrum_syscall3(long nr, long a1, long a2, long a3);
long ferrum_syscall4(long nr, long a1, long a2, long a3, long a4);
long ferrum_syscall5(long nr, long a1, long a2, long a3, long a4, long a5);
long ferrum_syscall6(long nr, long a1, long a2, long a3, long a4, long a5,
                     long a6);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_ABI_H */
