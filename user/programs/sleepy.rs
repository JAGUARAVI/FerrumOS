// sleepy: idle native child used by ptyprobe to verify a fatal default signal.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    loop {
        sleep(100);
    }
}
