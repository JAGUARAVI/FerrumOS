// secfd: fd teardown probe.
//
// Creates pipes until the fd table is full, never closes them, and exits.
// `close_task_fds` must walk the whole MAX_FDS table (3..16); the old loop
// stopped at 8, leaking every pipe whose fds landed at 8..15.  Running this
// probe twice and comparing the counts detects that leak.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut fds = [0i32; 2];
    let mut pipes = 0i32;
    for _ in 0..8 {
        if pipe(&mut fds) < 0 {
            break;
        }
        pipes += 1;
    }
    println!("secfd: pipes={}", Dec(pipes as i64));
    0
}
