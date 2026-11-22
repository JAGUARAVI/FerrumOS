// sleep: native delay utility used by the interactive shell job-control test.
//
// SYS_SLEEP is not interrupted by signals while it is blocked, so a single
// long sleep would defer SIGTSTP/SIGTERM delivery for the whole duration.
// Sleeping in short chunks keeps Ctrl-Z and `kill` responsive (the default
// stop/fatal action is applied at syscall return / timer preemption).
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_seconds(s: &[u8]) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    let mut n = 0u64;
    for &b in s {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.saturating_mul(10).saturating_add((b - b'0') as u64);
    }
    Some(n)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 2 {
        write_all(2, b"sleep: usage: sleep SECONDS...\n");
        return 2;
    }
    let mut total_ms = 0u64;
    for i in 1..argc {
        let Some(a) = (unsafe { argv_get(argc, argv, i) }) else {
            return 2;
        };
        match parse_seconds(a) {
            Some(s) => total_ms = total_ms.saturating_add(s.saturating_mul(1000)),
            None => {
                write_all(2, b"sleep: invalid time interval\n");
                return 1;
            }
        }
    }
    let mut left = total_ms;
    while left > 0 {
        let chunk = left.min(20);
        sleep(chunk);
        left -= chunk;
    }
    0
}
