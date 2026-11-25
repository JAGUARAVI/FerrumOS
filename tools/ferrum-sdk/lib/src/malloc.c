/* FerrumOS native SDK: allocator.
 *
 * Design (M1):
 *   - All heap memory comes from native SYS_MMAP (anonymous, eager zero-fill).
 *     The SDK never uses brk: the kernel documents mmap as the user
 *     allocation window, and brk/mmap are separate ranges with separate
 *     limits.
 *   - Small requests (<= 1024 bytes) are carved from 64 KiB slabs into 16-byte
 *     size classes.  Freed blocks go on a per-class free list and are reused;
 *     slabs are never returned to the kernel.
 *   - Larger requests are mmap'd directly with a 32-byte header recording the
 *     mapping base, the mapping length and the user length, and unmapped on
 *     free.
 *   - Over-aligned requests (`align > 16`) use the same 32-byte header and
 *     round the payload up inside the mapping, so `free()` always recovers the
 *     mapping from `ptr - 32` regardless of where the aligned payload landed.
 *
 * Limits (documented, not hidden):
 *   - Single-threaded.  There is no lock; SDK M1 has no threads.
 *   - Slabs are not coalesced or returned while any block in them is live.
 *     That is a fragmentation trade-off, not a leak of live data.
 *   - `free` on a pointer it did not return aborts instead of corrupting an
 *     unrelated mapping.
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <ferrum/abi.h>

#define FERRUM_SLAB_SIZE (64 * 1024)
#define FERRUM_SMALL_MAX 1024
#define FERRUM_ALIGN 16
#define FERRUM_CLASSES (FERRUM_SMALL_MAX / FERRUM_ALIGN)

#define FERRUM_LARGE_MAGIC 0x464552524c415247ULL /* "FERRLLARG" */
#define FERRUM_HDR_SIZE 32

struct ferrum_slab {
    struct ferrum_slab *next;
    size_t block_size;
    char *bump;
    char *end;
    /* data[] follows; the struct layout keeps it 32-byte aligned because the
     * mapping is page aligned and the struct is 32 bytes on x86_64. */
    char data[];
};

/* One header for every mmap-backed allocation (plain large and over-aligned).
 * It lives at `user_ptr - FERRUM_HDR_SIZE`; `base` and `map_len` describe the
 * whole mapping so `free` never has to guess. */
struct ferrum_hdr {
    uint64_t magic;
    uint64_t map_len;
    uint64_t user_len;
    uint64_t base;
};

_Static_assert(sizeof(struct ferrum_hdr) == FERRUM_HDR_SIZE,
               "allocator header size");

static void *g_free_list[FERRUM_CLASSES];
static struct ferrum_slab *g_slabs;

static size_t class_index(size_t n) {
    size_t idx = (n + FERRUM_ALIGN - 1) / FERRUM_ALIGN;
    if (idx == 0) {
        idx = 1;
    }
    return idx - 1;
}

static void *slab_alloc(size_t size) {
    struct ferrum_slab *s = g_slabs;
    while (s) {
        if (s->block_size == size && s->bump + size <= s->end) {
            void *p = s->bump;
            s->bump += size;
            return p;
        }
        s = s->next;
    }
    uintptr_t map = (uintptr_t)ferrum_syscall2(
        FERRUM_SYS_MMAP, FERRUM_SLAB_SIZE, FERRUM_MMAP_WRITE);
    if ((intptr_t)map < 0) {
        return NULL;
    }
    s = (struct ferrum_slab *)map;
    s->block_size = size;
    s->bump = s->data;
    s->end = (char *)map + FERRUM_SLAB_SIZE;
    s->next = g_slabs;
    g_slabs = s;
    void *p = s->bump;
    s->bump += size;
    return p;
}

/* Map `n` bytes of payload with `align`, returning the user pointer.  The
 * header always sits immediately before it. */
static void *map_alloc(size_t n, size_t align) {
    if (align < FERRUM_ALIGN) {
        align = FERRUM_ALIGN;
    }
    /* Worst case the aligned payload starts up to align-1 bytes past the
     * header, so reserve header + align-1 + n. */
    size_t need = FERRUM_HDR_SIZE + align - 1 + n;
    size_t map_len = (need + 4095) & ~(size_t)4095;
    uintptr_t base = (uintptr_t)ferrum_syscall2(
        FERRUM_SYS_MMAP, (long)map_len, FERRUM_MMAP_WRITE);
    if ((intptr_t)base < 0) {
        return NULL;
    }
    uintptr_t payload = base + FERRUM_HDR_SIZE;
    uintptr_t aligned = (payload + align - 1) & ~(uintptr_t)(align - 1);
    struct ferrum_hdr *h = (struct ferrum_hdr *)(aligned - FERRUM_HDR_SIZE);
    h->magic = FERRUM_LARGE_MAGIC;
    h->map_len = map_len;
    h->user_len = n;
    h->base = base;
    return (void *)aligned;
}

void *ferrum_malloc(size_t n) {
    if (n == 0) {
        n = 1;
    }
    if (n <= FERRUM_SMALL_MAX) {
        size_t idx = class_index(n);
        void *p = g_free_list[idx];
        if (p) {
            g_free_list[idx] = *(void **)p;
            return p;
        }
        return slab_alloc((idx + 1) * FERRUM_ALIGN);
    }
    return map_alloc(n, FERRUM_ALIGN);
}

void *malloc(size_t n) { return ferrum_malloc(n); }

void *calloc(size_t count, size_t size) {
    if (size != 0 && count > (size_t)-1 / size) {
        return NULL;
    }
    size_t n = count * size;
    void *p = ferrum_malloc(n);
    if (p) {
        memset(p, 0, n);
    }
    return p;
}

void ferrum_free(void *ptr) {
    if (ptr == NULL) {
        return;
    }
    struct ferrum_hdr *h =
        (struct ferrum_hdr *)((char *)ptr - FERRUM_HDR_SIZE);
    if (h->magic == FERRUM_LARGE_MAGIC) {
        uintptr_t base = (uintptr_t)h->base;
        size_t len = (size_t)h->map_len;
        h->magic = 0;
        (void)ferrum_syscall2(FERRUM_SYS_MUNMAP, (long)base, (long)len);
        return;
    }
    /* Small allocation: recover the size class from the owning slab.  Slabs
     * are page-aligned mappings, so a range comparison over the (short) slab
     * list is enough. */
    struct ferrum_slab *s = g_slabs;
    while (s) {
        char *end = (char *)s + FERRUM_SLAB_SIZE;
        if ((char *)ptr >= (char *)s && (char *)ptr < end) {
            size_t idx = class_index(s->block_size);
            *(void **)ptr = g_free_list[idx];
            g_free_list[idx] = ptr;
            return;
        }
        s = s->next;
    }
    /* Unknown pointer: abort rather than corrupt an unrelated mapping. */
    extern void abort(void);
    abort();
}

void free(void *ptr) { ferrum_free(ptr); }

void *realloc(void *ptr, size_t n) {
    if (ptr == NULL) {
        return ferrum_malloc(n);
    }
    if (n == 0) {
        ferrum_free(ptr);
        return NULL;
    }
    size_t old = 0;
    struct ferrum_hdr *h =
        (struct ferrum_hdr *)((char *)ptr - FERRUM_HDR_SIZE);
    if (h->magic == FERRUM_LARGE_MAGIC) {
        old = (size_t)h->user_len;
        /* Shrinking within the same page needs no new mapping. */
        if (n <= old) {
            h->user_len = n;
            return ptr;
        }
    } else {
        struct ferrum_slab *s = g_slabs;
        while (s) {
            char *end = (char *)s + FERRUM_SLAB_SIZE;
            if ((char *)ptr >= (char *)s && (char *)ptr < end) {
                old = s->block_size;
                break;
            }
            s = s->next;
        }
        if (old != 0 && n <= old) {
            return ptr;
        }
    }
    void *np = ferrum_malloc(n);
    if (!np) {
        return NULL;
    }
    memcpy(np, ptr, old < n ? old : n);
    ferrum_free(ptr);
    return np;
}

int posix_memalign(void **out, size_t align, size_t n) {
    if (out == NULL) {
        return FERRUM_EINVAL;
    }
    if (align < sizeof(void *) || (align & (align - 1)) != 0) {
        return FERRUM_EINVAL;
    }
    void *p;
    if (align <= FERRUM_ALIGN) {
        p = ferrum_malloc(n);
    } else {
        p = map_alloc(n == 0 ? 1 : n, align);
    }
    if (p == NULL) {
        return FERRUM_ENOMEM;
    }
    *out = p;
    return 0;
}

void *aligned_alloc(size_t align, size_t n) {
    /* C11 requires align to be a power of two and a multiple of sizeof(void*),
     * and (in C17) the size to be a multiple of align.  Accept a non-multiple
     * size rather than failing: the allocator has no constraint that needs it. */
    void *p = NULL;
    if (posix_memalign(&p, align, n) != 0) {
        return NULL;
    }
    return p;
}

void *memalign(size_t align, size_t n) { return aligned_alloc(align, n); }
