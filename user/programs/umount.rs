// umount: unmount TARGET through SYS_UMOUNT.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let a = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    if a.is_empty() {
        println!("usage: umount TARGET");
        return 2;
    }
    let r = umount(a);
    if r < 0 {
        println!("umount: failed ({})", Dec(r as i64));
        return 1;
    }
    0
}
