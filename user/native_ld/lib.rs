// libferrumdemo.so: the first native FerrumOS shared library.
//
// It is a freestanding no_std ET_DYN linked by user/native_ld/lib.ld.  It
// exports three functions used by the dynamic-link probe and, through a
// hand-written PLT call, imports `dyn_probe_callback` from the executable.
// That two-way resolution is the actual symbol resolution test: it is not a
// static link with extra steps.
#![no_std]
#![no_main]

#[panic_handler]
fn panic_handler(_: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

static mut COUNTER: u64 = 3;
static TEXT: &[u8] = b"native-shared-library";

/// Add `x` to the library's own mutable state.  The state lives in the
/// library's MAP_PRIVATE data segment, so it is per-process and survives
/// across calls.
#[no_mangle]
pub extern "C" fn demo_counter_add(x: u64) -> u64 {
    unsafe {
        COUNTER = COUNTER.wrapping_add(x);
        COUNTER
    }
}

/// Address of the library's read-only data.  The probe dereferences it to
/// prove that RIP-relative addressing works after the library is mapped at a
/// runtime-chosen base.
#[no_mangle]
pub extern "C" fn demo_text_ptr() -> *const u8 {
    TEXT.as_ptr()
}

#[no_mangle]
pub extern "C" fn demo_text_len() -> u64 {
    TEXT.len() as u64
}

core::arch::global_asm!(
    ".intel_syntax noprefix",
    ".section .text, \"ax\"",
    ".global call_callback_plt",
    ".type call_callback_plt, @function",
    "call_callback_plt:",
    "jmp dyn_probe_callback@PLT",
    ".size call_callback_plt, . - call_callback_plt",
    ".att_syntax prefix",
);

extern "C" {
    fn dyn_probe_callback(x: u64) -> u64;
    fn call_callback_plt(x: u64) -> u64;
}

/// Call back into the executable through a real x86_64 PLT slot.  Eager
/// binding patches the JUMP_SLOT at load time; lazy binding leaves it for
/// `native_lazy_resolver`.
#[no_mangle]
pub extern "C" fn demo_callback_sum(v: u64) -> u64 {
    let from_exec = unsafe { dyn_probe_callback(v) };
    from_exec.wrapping_add(unsafe { COUNTER })
}

/// Call through the PLT wrapper, for the lazy-binding measurement.
#[no_mangle]
pub extern "C" fn demo_callback_plt(v: u64) -> u64 {
    unsafe { call_callback_plt(v) }
}

#[no_mangle]
pub extern "C" fn demo_counter_get() -> u64 {
    unsafe { COUNTER }
}
