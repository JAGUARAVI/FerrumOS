// date: print the RTC/wall clock in YYYY-MM-DD HH:MM:SS form.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut buf = [0u8; 64];
    let n = time(&mut buf);
    if n > 0 {
        write_all(1, &buf[..n as usize]);
        0
    } else {
        println!("date: RTC unavailable");
        1
    }
}
