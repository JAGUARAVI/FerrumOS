// sleep: suspend the process for N seconds (integer; default 1).
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let a = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let secs = match core::str::from_utf8(a).ok().and_then(|s| s.parse::<u64>().ok()) {
        Some(v) => v,
        None => {
            if !a.is_empty() {
                println!("sleep: invalid interval");
                return 2;
            }
            1
        }
    };
    sleep(secs.saturating_mul(1000));
    0
}
