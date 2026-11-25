/* FerrumOS native SDK: syscall-backed POSIX-shaped I/O.
 *
 * Every function issues a native ABI v2 syscall (see <ferrum/abi.h>); there is
 * no Linux table, no vDSO dependency and no libc inherited from the host.
 * The wrappers use the same argument order as `user/userlib.rs` so a program
 * ported from the in-tree runtime keeps working unchanged:
 *
 *   open(path_ptr, path_len, flags)   -- not NUL terminated at the kernel
 *   read(fd, buf, len), write(fd, buf, len)
 *   lseek(fd, offset, whence)
 *   stat(path_ptr, path_len, out)
 *
 * The C library shape (`open(const char *, int, ...)`) is provided by the
 * thin wrappers in stdio.c/posix.c; this file is the raw layer.
 */

#include <ferrum/abi.h>
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

int errno = 0;

/* Convert a native negative return into -1 with errno set. */
long ferrum_check(long r) {
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    return r;
}

/* ------------------------------------------------------------------ */
/* Raw native calls (path + explicit length)                          */
/* ------------------------------------------------------------------ */

long ferrum_open_len(const void *path, size_t len, int flags) {
    return ferrum_check(ferrum_syscall3(FERRUM_SYS_OPEN, (long)(uintptr_t)path,
                                        (long)len, (long)flags));
}

long ferrum_stat_path(const void *path, size_t len, struct ferrum_fsstat *out) {
    return ferrum_check(ferrum_syscall3(FERRUM_SYS_STAT, (long)(uintptr_t)path,
                                        (long)len, (long)(uintptr_t)out));
}

long ferrum_stat_meta_path(const void *path, size_t len,
                           struct ferrum_fsmeta *out) {
    if (out == NULL) {
        errno = FERRUM_EFAULT;
        return -1;
    }
    out->version = FERRUM_STAT_META_VERSION;
    out->total_size = (uint32_t)sizeof(*out);
    return ferrum_check(ferrum_syscall3(FERRUM_SYS_STAT_META,
                                        (long)(uintptr_t)path, (long)len,
                                        (long)(uintptr_t)out));
}

long ferrum_readdir_len(const void *path, size_t len, struct ferrum_dirent *out,
                        size_t max) {
    return ferrum_check(ferrum_syscall4(FERRUM_SYS_READDIR,
                                        (long)(uintptr_t)path, (long)len,
                                        (long)(uintptr_t)out, (long)max));
}

/* ------------------------------------------------------------------ */
/* POSIX-shaped calls                                                 */
/* ------------------------------------------------------------------ */

long ferrum_write(int fd, const void *buf, size_t len) {
    return ferrum_check(
        ferrum_syscall3(FERRUM_SYS_WRITE, fd, (long)(uintptr_t)buf, (long)len));
}

long ferrum_read(int fd, void *buf, size_t len) {
    return ferrum_check(
        ferrum_syscall3(FERRUM_SYS_READ, fd, (long)(uintptr_t)buf, (long)len));
}

ssize_t write(int fd, const void *buf, size_t len) {
    return (ssize_t)ferrum_write(fd, buf, len);
}

ssize_t read(int fd, void *buf, size_t len) {
    return (ssize_t)ferrum_read(fd, buf, len);
}

int close(int fd) {
    long r = ferrum_syscall1(FERRUM_SYS_CLOSE, fd);
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    return 0;
}

/* The kernel takes an explicit path length, so strlen is a safe encoding: the
 * SDK's paths are C strings by construction.  A caller that needs embedded
 * NULs or a non-terminated buffer uses ferrum_open_len(). */
int open(const char *path, int flags, ...) {
    long r = ferrum_open_len(path, strlen(path), flags);
    return (int)r;
}

int creat(const char *path, mode_t mode) {
    (void)mode;
    return open(path, FERRUM_O_WRONLY | FERRUM_O_CREAT | FERRUM_O_TRUNC);
}

off_t lseek(int fd, off_t offset, int whence) {
    return (off_t)ferrum_check(
        ferrum_syscall3(FERRUM_SYS_LSEEK, fd, (long)offset, (long)whence));
}

int fstat(int fd, struct stat *st) {
    struct ferrum_fsstat raw;
    long r = ferrum_syscall2(FERRUM_SYS_FSTAT, fd, (long)(uintptr_t)&raw);
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    memset(st, 0, sizeof(*st));
    st->st_size = (off_t)raw.size;
    st->st_mode = (mode_t)(raw.kind == 1 ? (S_IFDIR | 0755)
                                         : (S_IFREG | 0644));
    st->st_nlink = 1;
    if (raw.kind == 2) {
        st->st_mode = S_IFCHR | 0666;
        st->st_rdev = 1;
    }
    return 0;
}

/* `struct stat` from the richest source available.  SYS_STAT_META carries
 * mode/uid/gid/nlink/times, so use it and fall back to SYS_STAT only when the
 * kernel declines the versioned request.  The size/kind fields agree. */
static int fill_stat(const char *path, struct stat *st) {
    struct ferrum_fsmeta meta;
    if (ferrum_stat_meta_path(path, strlen(path), &meta) == 0) {
        memset(st, 0, sizeof(*st));
        st->st_ino = (ino_t)meta.ino;
        st->st_size = (off_t)meta.size;
        st->st_mode = (mode_t)meta.mode;
        st->st_nlink = (nlink_t)meta.nlink;
        st->st_uid = (uid_t)meta.uid;
        st->st_gid = (gid_t)meta.gid;
        st->st_blksize = 4096;
        st->st_blocks = (off_t)meta.blocks;
        st->st_atime = (long)(meta.atime / 1000000000);
        st->st_mtime = (long)(meta.mtime / 1000000000);
        st->st_ctime = (long)(meta.ctime / 1000000000);
        if (meta.kind == 3) {
            st->st_rdev = 1;
        }
        return 0;
    }
    /* Keep the first failure's errno, but try the compact stat for a size. */
    int saved = errno;
    struct ferrum_fsstat raw;
    if (ferrum_stat_path(path, strlen(path), &raw) != 0) {
        return -1;
    }
    errno = saved;
    memset(st, 0, sizeof(*st));
    st->st_size = (off_t)raw.size;
    st->st_mode = (mode_t)(raw.kind == 1 ? (S_IFDIR | 0755)
                                         : (S_IFREG | 0644));
    st->st_nlink = 1;
    if (raw.kind == 2) {
        st->st_mode = S_IFCHR | 0666;
    }
    return 0;
}

int stat(const char *path, struct stat *st) { return fill_stat(path, st); }

/* Rich metadata: mode/uid/gid/times come from SYS_STAT_META.  The SDK
 * advertises this as `stat_meta()` because it is a native extension. */
int stat_meta(const char *path, struct ferrum_fsmeta *out) {
    return (int)ferrum_stat_meta_path(path, strlen(path), out);
}

int lstat(const char *path, struct stat *st) { return stat(path, st); }

int unlink(const char *path) {
    long r = ferrum_check(ferrum_syscall2(FERRUM_SYS_UNLINK,
                                          (long)(uintptr_t)path,
                                          (long)strlen(path)));
    return (int)r;
}

int rmdir(const char *path) {
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_RMDIR,
                                             (long)(uintptr_t)path,
                                             (long)strlen(path)));
}

int mkdir(const char *path, mode_t mode) {
    (void)mode;
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_MKDIR,
                                             (long)(uintptr_t)path,
                                             (long)strlen(path)));
}

int rename(const char *oldpath, const char *newpath) {
    return (int)ferrum_check(ferrum_syscall4(
        FERRUM_SYS_RENAME, (long)(uintptr_t)oldpath, (long)strlen(oldpath),
        (long)(uintptr_t)newpath, (long)strlen(newpath)));
}

int chmod(const char *path, mode_t mode) {
    return (int)ferrum_check(ferrum_syscall3(FERRUM_SYS_CHMOD,
                                             (long)(uintptr_t)path,
                                             (long)strlen(path), (long)mode));
}

int ftruncate(int fd, off_t len) {
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_FTRUNCATE, fd,
                                             (long)len));
}

int truncate(const char *path, off_t len) {
    int fd = open(path, FERRUM_O_WRONLY);
    if (fd < 0) {
        return -1;
    }
    int r = ftruncate(fd, len);
    int saved = errno;
    close(fd);
    errno = saved;
    return r;
}

int isatty(int fd) {
    /* No native isatty: a PTY/console read is the only signal.  Report false
     * rather than pretend; callers use SYS_IOCTL(TCGETS) when they need it. */
    (void)fd;
    errno = FERRUM_ENOTTY;
    return 0;
}

int dup2(int oldfd, int newfd) {
    return (int)ferrum_check(
        ferrum_syscall2(FERRUM_SYS_DUP2, oldfd, newfd));
}

int pipe(int fds[2]) {
    return (int)ferrum_check(ferrum_syscall1(FERRUM_SYS_PIPE,
                                             (long)(uintptr_t)fds));
}

/* ------------------------------------------------------------------ */
/* Memory mapping                                                     */
/* ------------------------------------------------------------------ */

void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    (void)addr;
    (void)flags;
    if (fd >= 0) {
        long r = ferrum_syscall5(FERRUM_SYS_MMAP_FD, fd, (long)len, (long)prot,
                                 2 /* MAP_PRIVATE */, (long)off);
        if (r < 0) {
            errno = (int)-r;
            return NULL;
        }
        return (void *)(uintptr_t)r;
    }
    long r = ferrum_syscall2(FERRUM_SYS_MMAP, (long)len, (long)prot);
    if (r < 0) {
        errno = (int)-r;
        return NULL;
    }
    return (void *)(uintptr_t)r;
}

int munmap(void *addr, size_t len) {
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_MUNMAP,
                                             (long)(uintptr_t)addr,
                                             (long)len));
}

void *sbrk(intptr_t increment) {
    long cur = ferrum_syscall1(FERRUM_SYS_BRK, 0);
    if (cur < 0) {
        errno = (int)-cur;
        return (void *)-1;
    }
    if (increment == 0) {
        return (void *)(uintptr_t)cur;
    }
    long next = ferrum_syscall1(FERRUM_SYS_BRK, cur + (long)increment);
    if (next < 0) {
        errno = (int)-next;
        return (void *)-1;
    }
    return (void *)(uintptr_t)cur;
}

/* ------------------------------------------------------------------ */
/* Process                                                            */
/* ------------------------------------------------------------------ */

int getpid(void) { return (int)ferrum_syscall0(FERRUM_SYS_GETPID); }
int getppid(void) { return (int)ferrum_syscall0(FERRUM_SYS_GETPPID); }

unsigned sleep_ms(unsigned ms) {
    long r = ferrum_syscall1(FERRUM_SYS_SLEEP, (long)ms);
    return r < 0 ? 0 : (unsigned)r;
}

unsigned sleep(unsigned seconds) { return sleep_ms(seconds * 1000); }

int usleep(unsigned usec) {
    sleep_ms(usec / 1000);
    return 0;
}

void _exit(int code);

int ferrum_yield(void) { return (int)ferrum_syscall0(FERRUM_SYS_YIELD); }

int spawn(const char *path) {
    return (int)ferrum_check(ferrum_syscall3(FERRUM_SYS_SPAWN,
                                             (long)(uintptr_t)path,
                                             (long)strlen(path), -1));
}

int wait_pid(int pid) {
    return (int)ferrum_check(
        ferrum_syscall1(FERRUM_SYS_WAIT, (long)pid));
}

int kill(int pid, int sig_or_code) {
    return (int)ferrum_check(
        ferrum_syscall2(FERRUM_SYS_KILL, (long)pid, (long)sig_or_code));
}

long uptime_ms(void) {
    return ferrum_syscall0(FERRUM_SYS_UPTIME);
}

long clock_gettime_ns(int clockid) {
    struct ferrum_timespec ts;
    long r = ferrum_syscall2(FERRUM_SYS_CLOCK_GETTIME, (long)clockid,
                             (long)(uintptr_t)&ts);
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    return (long)(ts.tv_sec * 1000000000L + ts.tv_nsec);
}

/* POSIX-shaped clock_gettime.  `<time.h>` declares `struct timespec` with the
 * same two i64 fields the native ABI uses, so the kernel writes directly into
 * the caller's object; no translation is needed. */
int clock_gettime(int clockid, struct timespec *ts) {
    if (ts == NULL) {
        errno = FERRUM_EFAULT;
        return -1;
    }
    long r = ferrum_syscall2(FERRUM_SYS_CLOCK_GETTIME, (long)clockid,
                             (long)(uintptr_t)ts);
    if (r < 0) {
        errno = (int)-r;
        return -1;
    }
    return 0;
}

/* Wall-clock seconds since the Unix epoch. */
time_t time(time_t *out) {
    struct timespec ts = {0, 0};
    if (clock_gettime(FERRUM_CLOCK_REALTIME, &ts) != 0) {
        if (out != NULL) {
            *out = 0;
        }
        return (time_t)-1;
    }
    if (out != NULL) {
        *out = ts.tv_sec;
    }
    return ts.tv_sec;
}

uint64_t ferrum_uptime_ms(void) { return (uint64_t)uptime_ms(); }

int getrandom(void *buf, size_t len) {
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_RANDOM,
                                             (long)(uintptr_t)buf,
                                             (long)len));
}

int uname_text(char *buf, size_t len) {
    return (int)ferrum_check(ferrum_syscall2(FERRUM_SYS_UNAME,
                                             (long)(uintptr_t)buf,
                                             (long)len));
}
