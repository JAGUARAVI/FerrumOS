// ps: list kernel tasks through SYS_PS.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn state_name(s: u8) -> &'static [u8] {
    match s {
        0 => b"unused",
        1 => b"ready",
        2 => b"run",
        3 => b"block",
        4 => b"sleep",
        5 => b"zombie",
        6 => b"stop",
        _ => b"?",
    }
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut out = [PsEntry::zeroed(); 128];
    let n = ps(&mut out);
    if n < 0 {
        println!("ps: failed ({})", Dec(n as i64));
        return 1;
    }
    println!("  PID  PPID  STAT   PRI  NAME");
    for e in &out[..(n as usize).min(out.len())] {
        print!("  {:>3}  {:>4}  ", Dec(e.pid as i64), Dec(e.ppid as i64));
        let st = state_name(e.state);
        write_all(1, st);
        for _ in st.len()..6 {
            write_all(1, b" ");
        }
        print!("  {:>3}  ", Dec(e.prio as i64));
        write_all(1, e.name_bytes());
        if e.user != 0 {
            write_all(1, b" [user]");
        }
        write_all(1, b"\n");
    }
    0
}
