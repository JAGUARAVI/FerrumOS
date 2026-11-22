// env: print the environment passed to this process.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut i = 0usize;
    while let Some(e) = env_get(i) {
        write_all(1, e);
        write_all(1, b"\n");
        i += 1;
    }
    0
}
