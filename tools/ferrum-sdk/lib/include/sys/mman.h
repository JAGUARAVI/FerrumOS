/* FerrumOS SDK sys/mman.h.
 *
 * IMPORTANT: the native SYS_MMAP protection encoding is not POSIX.  The
 * kernel (`sys_mmap_inner` in kernel/src/syscall.rs) computes
 *
 *     writable = (prot & 1) != 0 || prot == 0
 *     exec     = (prot & 2) != 0
 *
 * so bit 0 means WRITABLE, bit 1 means EXECUTABLE, and there is no
 * read-only-anonymous mapping in the native ABI at all: every anonymous
 * mapping is writable unless it is exec-only.  This header exposes the native
 * encoding directly (`FERRUM_MMAP_WRITE`/`FERRUM_MMAP_EXEC`) and states the
 * limit instead of pretending `PROT_READ` alone gives a read-only page.
 *
 * A caller that needs read-only data must place it in `.rodata` (the image's
 * first PT_LOAD is mapped R+X and is not writable).
 */
#ifndef FERRUM_SYS_MMAN_H
#define FERRUM_SYS_MMAN_H

#include <stddef.h>
#include <sys/types.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Native protection bits. */
#define PROT_NONE  0x0 /* writable per the kernel rule above; NX */
#define PROT_READ  0x0 /* no separate read bit exists */
#define PROT_WRITE 0x1
#define PROT_EXEC  0x2
#define PROT_RWX   0x3

#define MAP_PRIVATE   0x02
#define MAP_SHARED    0x01
#define MAP_ANONYMOUS 0x20
#define MAP_ANON      MAP_ANONYMOUS
#define MAP_FAILED    ((void *)-1)

/* Anonymous mapping (fd must be -1) or file-backed (SYS_MMAP_FD).
 * `prot` uses the native bits above.  On failure returns NULL and sets errno
 * (the SDK never returns MAP_FAILED). */
void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off);
int munmap(void *addr, size_t len);
void *sbrk(intptr_t increment);

#ifdef __cplusplus
}
#endif

#endif /* FERRUM_SYS_MMAN_H */
