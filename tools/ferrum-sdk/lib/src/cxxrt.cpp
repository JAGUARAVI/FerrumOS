/* FerrumOS native SDK: minimal C++ runtime (no libstdc++, no libsupc++).
 *
 * Compiled ABI: Itanium C++ ABI for static objects, vtables, guards and
 * new/delete.  The supported subset is the one the SDK wrapper enables:
 * -fno-exceptions -fno-rtti -fno-threadsafe-statics.
 *
 * What works:
 *   - static constructors/destructors through .init_array/.fini_array and
 *     __cxa_atexit (see crt.c);
 *   - global and local `operator new`/`delete` (including nothrow and
 *     sized/aligned forms) over the SDK allocator;
 *   - guard variables for function-local statics;
 *   - virtual dispatch and pure-virtual reporting;
 *   - `__cxa_guard_abort`/`__cxa_pure_virtual` failure paths.
 *
 * What does NOT work (documented non-claims):
 *   - exceptions (throw/try/catch), RTTI (typeid/dynamic_cast),
 *   - thread-safe local statics (compiled with -fno-threadsafe-statics),
 *   - the full <cstdio>/<string>/<vector> library (the SDK ships C headers and
 *     a small freestanding C++ header set instead).
 */

#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <new>
#include <ferrum/abi.h>

/* Itanium ABI: a guard is a byte whose low bit is "initialised" and whose
 * two's-complement negative values count in-progress initialisers.  In M1
 * there are no threads, so acquire/release are a single-threaded handshake:
 * acquire returns 1 to tell the compiler "run the initialiser", release sets
 * the byte.  If an initialiser fails, abort releases the guard. */
extern "C" int __cxa_guard_acquire(uint64_t *guard) {
    const unsigned char *g = (const unsigned char *)guard;
    if ((g[0] & 1) != 0) {
        return 0;
    }
    return 1;
}

extern "C" void __cxa_guard_release(uint64_t *guard) {
    unsigned char *g = (unsigned char *)guard;
    /* Preserve the in-progress count semantics: the compiler only checks the
     * low bit, so storing 1 is the ABI's "initialised" state. */
    g[0] = 1;
    for (unsigned i = 1; i < 8; i++) {
        g[i] = 0;
    }
}

extern "C" void __cxa_guard_abort(uint64_t *guard) {
    unsigned char *g = (unsigned char *)guard;
    for (unsigned i = 0; i < 8; i++) {
        g[i] = 0;
    }
}

/* A pure-virtual call is a program bug.  Report on stderr and exit 127 --
 * there is no unwinder to throw with. */
extern "C" void __cxa_pure_virtual(void) {
    static const char msg[] =
        "ferrum: pure virtual function called (no RTTI/exceptions in SDK M1)\n";
    (void)ferrum_syscall3(FERRUM_SYS_WRITE, 2, (long)(uintptr_t)msg,
                          (long)(sizeof(msg) - 1));
    for (;;) {
        (void)ferrum_syscall1(FERRUM_SYS_EXIT, 127);
    }
}

extern "C" void __cxa_deleted_virtual(void) {
    static const char msg[] = "ferrum: deleted virtual function called\n";
    (void)ferrum_syscall3(FERRUM_SYS_WRITE, 2, (long)(uintptr_t)msg,
                          (long)(sizeof(msg) - 1));
    for (;;) {
        (void)ferrum_syscall1(FERRUM_SYS_EXIT, 127);
    }
}

/* A static executable has no DSOs; the handle is only used as an identity
 * token for __cxa_atexit grouping, so one dummy object is enough. */
extern "C" {
void *__dso_handle = &__dso_handle;
}

/* ------------------------------------------------------------------ */
/* operator new / delete                                             */
/* ------------------------------------------------------------------ */

static void *ferrum_cpp_alloc(size_t n, size_t align) {
    if (align == 0 || align <= 16) {
        void *p = malloc(n == 0 ? 1 : n);
        if (p == NULL) {
            abort();
        }
        return p;
    }
    void *p = aligned_alloc(align, n == 0 ? 1 : n);
    if (p == NULL) {
        abort();
    }
    return p;
}

void *operator new(size_t n) { return ferrum_cpp_alloc(n, 0); }
void *operator new[](size_t n) { return ferrum_cpp_alloc(n, 0); }

void *operator new(size_t n, const std::nothrow_t &) noexcept {
    return malloc(n == 0 ? 1 : n);
}
void *operator new[](size_t n, const std::nothrow_t &) noexcept {
    return malloc(n == 0 ? 1 : n);
}

void *operator new(size_t n, std::align_val_t align) {
    return ferrum_cpp_alloc(n, (size_t)align);
}
void *operator new[](size_t n, std::align_val_t align) {
    return ferrum_cpp_alloc(n, (size_t)align);
}

void *operator new(size_t n, std::align_val_t align,
                   const std::nothrow_t &) noexcept {
    return aligned_alloc((size_t)align, n == 0 ? 1 : n);
}
void *operator new[](size_t n, std::align_val_t align,
                     const std::nothrow_t &) noexcept {
    return aligned_alloc((size_t)align, n == 0 ? 1 : n);
}

void operator delete(void *p) noexcept { free(p); }
void operator delete[](void *p) noexcept { free(p); }
void operator delete(void *p, size_t) noexcept { free(p); }
void operator delete[](void *p, size_t) noexcept { free(p); }
void operator delete(void *p, const std::nothrow_t &) noexcept { free(p); }
void operator delete[](void *p, const std::nothrow_t &) noexcept { free(p); }
void operator delete(void *p, std::align_val_t) noexcept { free(p); }
void operator delete[](void *p, std::align_val_t) noexcept { free(p); }
void operator delete(void *p, size_t, std::align_val_t) noexcept { free(p); }
void operator delete[](void *p, size_t, std::align_val_t) noexcept { free(p); }

/* Placement new/delete are inline in the SDK's <new> (the standard requires
 * them to be replaceable but every translation unit may define its own copy);
 * only the nothrow tag object needs one out-of-line definition. */
namespace std {
const nothrow_t nothrow = nothrow_t();
}
