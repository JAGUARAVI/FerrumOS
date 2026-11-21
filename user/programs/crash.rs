// crash: deliberately fault in user mode so the kernel's fault path and the
// shell's exit-status reporting can be exercised.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    println!("crash: faulting now");
    // 0xdead0000 lies inside the user VA window but is not in any mapping.
    unsafe {
        core::ptr::write_volatile(0xdead_0000 as *mut u64, 0xdead_beef);
    }
    // Should be unreachable: the kernel terminates the process on the fault.
    println!("crash: survived the fault (kernel did not kill us)");
    0
}
