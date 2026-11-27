/* FerrumOS native ABI constant definitions (C view).
 *
 * This is the authoritative C mirror of kernel/src/syscall.rs for the SDK.
 * It is deliberately a separate file from <ferrum/abi.h> (the freestanding
 * SDK header) so a musl build and an SDK build can share the numbers without
 * one including the other's shims.
 */
#ifndef _FERRUM_NATIVE_ABI_H
#define _FERRUM_NATIVE_ABI_H

/* Numbers 0..109; 66 retired; 93/95/96/104/108 reserved. */
#define FERRUM_SYS_EXIT              0
#define FERRUM_SYS_WRITE             1
#define FERRUM_SYS_READ              2
#define FERRUM_SYS_GETPID            3
#define FERRUM_SYS_YIELD             4
#define FERRUM_SYS_SLEEP             5
#define FERRUM_SYS_UPTIME            6
#define FERRUM_SYS_BRK               7
#define FERRUM_SYS_OPEN              8
#define FERRUM_SYS_CLOSE             9
#define FERRUM_SYS_TICKS             10
#define FERRUM_SYS_GETPPID           11
#define FERRUM_SYS_UNAME             12
#define FERRUM_SYS_KILL              13
#define FERRUM_SYS_WAIT              14
#define FERRUM_SYS_SPAWN             15
#define FERRUM_SYS_READDIR           16
#define FERRUM_SYS_STAT              17
#define FERRUM_SYS_TIME              18
#define FERRUM_SYS_INFO              19
#define FERRUM_SYS_FB_INFO           20
#define FERRUM_SYS_FB_MAP            21
#define FERRUM_SYS_INPUT             22
#define FERRUM_SYS_MMAP              23
#define FERRUM_SYS_MUNMAP            24
#define FERRUM_SYS_PIPE              25
#define FERRUM_SYS_RANDOM            26
#define FERRUM_SYS_GUI               27
#define FERRUM_SYS_PS                28
#define FERRUM_SYS_MKDIR             29
#define FERRUM_SYS_UNLINK            30
#define FERRUM_SYS_WRITE_FILE        31
#define FERRUM_SYS_SHUTDOWN          32
#define FERRUM_SYS_SOCKET            33
#define FERRUM_SYS_CONNECT           34
#define FERRUM_SYS_SEND              35
#define FERRUM_SYS_RECV              36
#define FERRUM_SYS_RESOLVE           37
#define FERRUM_SYS_NETINFO           38
#define FERRUM_SYS_MOUNT             39
#define FERRUM_SYS_UMOUNT            40
#define FERRUM_SYS_MOUNTS            41
#define FERRUM_SYS_RENAME            42
#define FERRUM_SYS_CLIPBOARD_SET     43
#define FERRUM_SYS_CLIPBOARD_GET     44
#define FERRUM_SYS_LSEEK             45
#define FERRUM_SYS_FSTAT             46
#define FERRUM_SYS_FTRUNCATE         47
#define FERRUM_SYS_RMDIR             48
#define FERRUM_SYS_CHMOD             49
#define FERRUM_SYS_CHOWN             50
#define FERRUM_SYS_LINK              51
#define FERRUM_SYS_SYMLINK           52
#define FERRUM_SYS_READLINK          53
#define FERRUM_SYS_DUP2              54
#define FERRUM_SYS_SPAWN_EX          55
#define FERRUM_SYS_EXEC              56
#define FERRUM_SYS_SPAWN_LINUX       57
#define FERRUM_SYS_IOCTL             58
#define FERRUM_SYS_SETSID            59
#define FERRUM_SYS_GETPGRP           60
#define FERRUM_SYS_GETSID            61
#define FERRUM_SYS_SIGACTION         62
#define FERRUM_SYS_SIGRETURN         63
#define FERRUM_SYS_SIGPROCMASK       64
#define FERRUM_SYS_WAIT_STATUS       65
#define FERRUM_SYS_SETPGID           67
#define FERRUM_SYS_SOCKETPAIR        68
#define FERRUM_SYS_BIND              69
#define FERRUM_SYS_LISTEN            70
#define FERRUM_SYS_ACCEPT            71
#define FERRUM_SYS_SENDMSG           72
#define FERRUM_SYS_RECVMSG           73
#define FERRUM_SYS_MEMFD_CREATE      74
#define FERRUM_SYS_MMAP_FD           75
#define FERRUM_SYS_POLL              76
#define FERRUM_SYS_CLOCK_GETTIME     77
#define FERRUM_SYS_READV             78
#define FERRUM_SYS_WRITEV            79
#define FERRUM_SYS_POLLSET_REGISTER  80
#define FERRUM_SYS_POLLSET_WAIT      81
#define FERRUM_SYS_POLLSET_FREE      82
#define FERRUM_SYS_FORK              83
#define FERRUM_SYS_THREAD_CREATE     84
#define FERRUM_SYS_THREAD_JOIN       85
#define FERRUM_SYS_THREAD_DETACH     86
#define FERRUM_SYS_GETTID            87
#define FERRUM_SYS_SET_TLS           88
#define FERRUM_SYS_GET_TLS           89
#define FERRUM_SYS_MMAP_LAZY         90
#define FERRUM_SYS_THREAD_EXIT       91
#define FERRUM_SYS_FUTEX             92
#define FERRUM_SYS_MPROTECT          94
#define FERRUM_SYS_THREAD_JOIN_TIMEOUT 97
#define FERRUM_SYS_CRED              98
#define FERRUM_SYS_SESSION           99
#define FERRUM_SYS_AUDIT             100
#define FERRUM_SYS_PEERCRED          101
#define FERRUM_SYS_NETCTL            102
#define FERRUM_SYS_HOSTNAME          103
#define FERRUM_SYS_STAT_META         105
#define FERRUM_SYS_CHDIR             106
#define FERRUM_SYS_GETCWD            107
#define FERRUM_SYS_MMAP_INFO         108
#define FERRUM_SYS_PING              109

/* Native errno values (negative returns).  These are NOT the Linux numbers;
 * ferrum/errno_map.c converts them to POSIX errno. */
#define FERRUM_EINVAL       (-1)
#define FERRUM_ENOMEM       (-2)
#define FERRUM_ENOENT       (-3)
#define FERRUM_EBADF        (-4)
#define FERRUM_EFAULT       (-5)
#define FERRUM_EAGAIN       (-6)
#define FERRUM_EINTR        (-7)
#define FERRUM_ENOSYS       (-8)

/* Native open(2) flags (kernel/src/syscall.rs O_*).  These are the Linux
 * x86_64 values for the subset the kernel accepts; ferrum/translate.c
 * rejects the rest explicitly instead of passing unknown bits. */
#define FERRUM_O_RDONLY     0
#define FERRUM_O_WRONLY     1
#define FERRUM_O_RDWR       2
#define FERRUM_O_ACCMODE    3
#define FERRUM_O_CREAT      0x40
#define FERRUM_O_EXCL       0x80
#define FERRUM_O_NOCTTY     0x100
#define FERRUM_O_TRUNC      0x200
#define FERRUM_O_APPEND     0x400
#define FERRUM_O_NONBLOCK   0x800
#define FERRUM_O_DIRECTORY  0x10000
#define FERRUM_O_NOFOLLOW   0x20000
#define FERRUM_O_CLOEXEC    0x80000

/* Native mmap protection: bit 0 writable, bit 1 executable (NOT Linux
 * PROT_*).  Anonymous only; there is no file-backed native mmap. */
#define FERRUM_PROT_WRITE   1
#define FERRUM_PROT_EXEC    2

/* SYS_STAT_META wire structure (80 bytes, kernel FsMeta). */
struct ferrum_fsmeta {
	uint32_t version;
	uint32_t total_size;
	uint64_t ino;
	uint64_t size;
	uint64_t atime;
	uint64_t mtime;
	uint64_t ctime;
	uint32_t mode;
	uint32_t uid;
	uint32_t gid;
	uint32_t nlink;
	uint32_t blocks;
	uint32_t kind;
	uint32_t flags;
};

/* SYS_STAT wire structure (16 bytes). */
struct ferrum_fsstat {
	uint64_t size;
	uint32_t kind;
	uint32_t pad;
};

/* SYS_FSTAT is the same 16-byte record. */

/* SYS_READDIR record (272 bytes, v2 layout). */
struct ferrum_dirent {
	char name[256];
	uint8_t kind;
	uint8_t version;
	uint8_t pad[2];
	uint32_t node;
	uint64_t size;
};

#define FERRUM_READDIR_V2 0x80000000u
#define FERRUM_STAT_META_VERSION 1u

#endif
