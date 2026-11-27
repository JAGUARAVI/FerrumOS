/* FerrumOS native SDK: startup constructor sequence for musl.
 *
 * musl's `src/env/__libc_start_main.c` calls `__libc_start_init()`, a weak
 * symbol whose default body runs `.init_array` in order.  This definition
 * replaces it so the image's FDE table can be registered at exactly the right
 * moment:
 *
 *   * AFTER __init_libc has installed the thread pointer (libunwind's cache
 *     mutex and its allocation both need a working TCB);
 *   * BEFORE any constructor runs (a global object's constructor may throw,
 *     and the unwinder must already know the FDEs).
 *
 * libunwind finds call-frame information through `dl_iterate_phdr`, which on
 * Linux walks each object's PT_GNU_EH_FRAME segment.  A native static
 * ET_EXEC has no such segment and no AT_PHDR, so
 * `__unw_add_dynamic_eh_frame_section` is used: it walks the whole
 * `.eh_frame` and adds one cache entry per FDE, which is what
 * `_Unwind_RaiseException` and `__gxx_personality_v0` consult by PC.
 *
 * Both libunwind and .eh_frame are optional: a pure C image links neither
 * and the weak symbols make this a constructor loop.
 */
#include <stddef.h>

typedef void (*ferrum_init_fn)(void);

extern ferrum_init_fn __init_array_start[] __attribute__((__weak__));
extern ferrum_init_fn __init_array_end[] __attribute__((__weak__));

/* libunwind (present only in a C++ link). */
extern void __unw_add_dynamic_eh_frame_section(unsigned long)
	__attribute__((__weak__));
extern char __eh_frame_start[] __attribute__((__weak__));
extern char __eh_frame_end[] __attribute__((__weak__));

void __libc_start_init(void)
{
	if (__unw_add_dynamic_eh_frame_section && __eh_frame_start &&
	    __eh_frame_end > __eh_frame_start)
		__unw_add_dynamic_eh_frame_section(
			(unsigned long)(size_t)__eh_frame_start);
	if (__init_array_start && __init_array_end) {
		size_t n = (size_t)(__init_array_end - __init_array_start);
		for (size_t i = 0; i < n; i++) {
			if (__init_array_start[i] != NULL)
				__init_array_start[i]();
		}
	}
}
