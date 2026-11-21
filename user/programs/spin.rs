// spin: long-lived process for signal/kill testing by the shell.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let pid = getpid();
    let mut k: u64 = 0;
    loop {
        k = k.wrapping_add(1);
        println!("spin: pid={} tick={}", Dec(pid as i64), Dec(k as i64));
        let r = sleep(500);
        if r < 0 && r != EINTR {
            println!("spin: sleep failed ({})", Dec(r as i64));
        }
    }
}
