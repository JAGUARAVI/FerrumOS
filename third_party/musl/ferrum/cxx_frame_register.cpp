/* FerrumOS native C++ runtime: register the image's .eh_frame.
 *
 * libunwind finds call-frame information through `dl_iterate_phdr`, which on
 * Linux walks each loaded object's PT_GNU_EH_FRAME.  A native static ET_EXEC
 * has no PT_GNU_EH_FRAME segment, and because its ELF header is not inside a
 * PT_LOAD the kernel publishes no AT_PHDR for musl's static
 * dl_iterate_phdr to walk either.
 *
 * libunwind's static-link contract is used instead.
 * `__unw_add_dynamic_eh_frame_section` walks the whole section and adds one
 * cache entry per FDE, which is what `_Unwind_RaiseException` and
 * `__gxx_personality_v0` consult by PC.
 *
 * This runs from a constructor, i.e. after __libc_start_main has installed
 * the thread pointer and the constructors have been reached in order.  It
 * must not run earlier: libunwind's FDE cache is protected by a pthread
 * mutex and the cache itself allocates with malloc.
 */
extern "C" void __unw_add_dynamic_eh_frame_section(unsigned long);
extern "C" char __eh_frame_start[] __attribute__((__weak__));
extern "C" char __eh_frame_end[] __attribute__((__weak__));

static void __ferrum_register_eh_frame_impl(void) {
  if (__eh_frame_start && __eh_frame_end > __eh_frame_start)
    __unw_add_dynamic_eh_frame_section(
        reinterpret_cast<unsigned long>(__eh_frame_start));
}

/* The lowest constructor priority runs before any user constructor that
 * could throw.  `__attribute__((constructor(101)))` is the earliest
 * portable priority. */
__attribute__((constructor(101))) static void __ferrum_eh_frame_ctor(void) {
  __ferrum_register_eh_frame_impl();
}

/* Keep an explicit symbol so a caller can register on demand (and so the
 * object is never dead-stripped when only constructors reference it). */
extern "C" void __ferrum_register_eh_frame(void) {
  __ferrum_register_eh_frame_impl();
}
