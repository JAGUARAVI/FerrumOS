/* FerrumOS loadable-module ABI (M1).
 *
 * This header is the *entire* kernel interface a module may use.  The loader
 * rejects undefined symbols that are not on this list.  Modules are compiled
 * as freestanding ELF64 ET_REL with the kernel code model:
 *
 *   clang -target x86_64-unknown-none -O2 -ffreestanding -fno-pic -fno-pie \
 *         -fno-stack-protector -mno-red-zone -mno-sse -mno-mmx \
 *         -mcmodel=kernel -fno-asynchronous-unwind-tables -fno-unwind-tables \
 *         -fno-common -c module.c -o module.ko
 *
 * The module must define:
 *
 *   int  fmod_init(void);   // 0 or a negative Linux errno
 *   void fmod_exit(void);   // unregister devices and free allocations
 *
 * and a NUL-separated `.modinfo` section with at least:
 *
 *   name=<unique-name>
 *   vermagic=6.1.0-ferrum
 *
 * Optional: version=, license=, author=, description=, parm=.
 */
#ifndef FMOD_H
#define FMOD_H

typedef unsigned long fmod_u64;
typedef unsigned int fmod_u32;

struct fmod_fops {
    long (*open)(fmod_u64 dev);
    void (*release)(fmod_u64 dev);
    long (*read)(fmod_u64 dev, void *buf, fmod_u64 len, fmod_u64 offset);
    long (*write)(fmod_u64 dev, const void *buf, fmod_u64 len, fmod_u64 offset);
};

/* Serial console, newline appended when missing.  `len` is bounded at 4 KiB
 * by the kernel. */
extern void fmod_log(const char *msg, fmod_u64 len);

/* Kernel heap.  The allocator guarantees 16-byte alignment for align <= 16;
 * size is bounded at 1 MiB.  Returns 0 on failure. */
extern void *fmod_alloc(fmod_u64 size, fmod_u64 align);
extern void fmod_free(void *ptr);

/* Monotonic uptime in milliseconds. */
extern fmod_u64 fmod_uptime_ms(void);

/* Parameter supplied to init_module/finit_module as `key=value`, or 0.
 * The returned pointer is NUL-terminated and remains valid until unload. */
extern const char *fmod_param_get(const char *name, fmod_u64 len);

/* Register/unregister one /dev character device.  The fops table and every
 * non-null callback must live in this module.  Registration returns a dev id
 * >= 0 or a negative errno; the node is removed by unregister or by the
 * loader after a failed init.  While any descriptor is open the module's
 * refcount is nonzero and delete_module refuses to unload it. */
extern long fmod_chardev_register(const char *name, fmod_u64 len,
                                  const struct fmod_fops *fops);
extern long fmod_chardev_unregister(long id);

#define FMOD_LOG(s) fmod_log((s), sizeof(s) - 1)

#endif
