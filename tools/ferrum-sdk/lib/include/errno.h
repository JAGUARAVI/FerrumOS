/* FerrumOS SDK errno.h: the native compact errno space.
 *
 * Values are positive (POSIX style); the SDK stores them in `errno` and
 * returns -1 from a failing call that returns -1 (the raw `ferrum_syscall*`
 * entry points return the negative native value directly).
 *
 * IMPORTANT — a documented native ABI wart:
 * the shared VFS layer (`kernel/src/mount.rs::errno`) returns Linux-style
 * codes, and its "not found" value is **-2**, which is the same number as the
 * native `ENOMEM`.  Native `stat` reports a missing path as -3 (ENOENT) while
 * `open`/`unlink`/`rmdir`/`mkdir`/`rename`/`chmod` report -2.  In-tree
 * programs therefore treat both.  The SDK keeps `errno` byte-exact (it never
 * silently rewrites a kernel return) and offers `ferrum_errno_is_missing()`
 * for the "path does not exist" predicate, which is the one portable test.
 * Do not use `errno == ENOENT` alone for a missing `open()`.
 */
#ifndef FERRUM_ERRNO_H
#define FERRUM_ERRNO_H

#include <ferrum/abi.h>

#ifdef __cplusplus
extern "C" {
#endif

extern int errno;

#define EINVAL   FERRUM_EINVAL
#define ENOMEM   FERRUM_ENOMEM
#define ENOENT   FERRUM_ENOENT
#define EBADF    FERRUM_EBADF
#define EFAULT   FERRUM_EFAULT
#define EAGAIN   FERRUM_EAGAIN
#define EINTR    FERRUM_EINTR
#define ENOSYS   FERRUM_ENOSYS
#define EEXIST   FERRUM_EEXIST
#define EACCES   FERRUM_EACCES
#define ENODEV   FERRUM_ENODEV
#define ENOTDIR  FERRUM_ENOTDIR
#define EISDIR   FERRUM_EISDIR
#define ENOTTY   FERRUM_ENOTTY
#define ESPIPE   FERRUM_ESPIPE
#define ELOOP    FERRUM_ELOOP
#define ENETDOWN FERRUM_ENETDOWN
#define EIO      FERRUM_EIO
#define EBUSY    FERRUM_EBUSY
#define ENOSPC   FERRUM_ENOSPC
#define EROFS    FERRUM_EROFS
#define ENAMETOOLONG FERRUM_ENAMETOOLONG
#define ENOTEMPTY    FERRUM_ENOTEMPTY
#define EOPNOTSUPP   FERRUM_EOPNOTSUPP

/* The shared VFS reports a missing path as -2, colliding with ENOMEM.  This
 * predicate covers both spellings and is what the SDK's own callers use. */
static inline int ferrum_errno_is_missing(int e) {
    return e == FERRUM_ENOENT || e == FERRUM_ENOMEM;
}

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_ERRNO_H */
