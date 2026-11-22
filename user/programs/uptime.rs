// uptime: report system uptime and task count from SYS_INFO.
#![no_std]
#![no_main]

include!("../userlib.rs");

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut si = SysInfo::zeroed();
    let r = info(&mut si);
    if r < 0 {
        println!("uptime: info failed ({})", Dec(r as i64));
        return 1;
    }
    let secs = si.uptime_ms / 1000;
    let days = secs / 86400;
    let hours = (secs / 3600) % 24;
    let mins = (secs / 60) % 60;
    let s = secs % 60;
    print!("up ");
    if days > 0 {
        print!("{} day{}, ", Dec(days as i64), if days == 1 { "" } else { "s" });
    }
    println!("{}:{:02}:{:02}, {} task{}, {} CPU{}",
             Dec(hours as i64), Dec(mins as i64), Dec(s as i64),
             Dec(si.tasks as i64), if si.tasks == 1 { "" } else { "s" },
             Dec(si.cpu_count as i64), if si.cpu_count == 1 { "" } else { "s" });
    0
}
