// free: report physical memory accounting from SYS_INFO.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn mib(bytes: u64) -> i64 {
    (bytes / (1024 * 1024)) as i64
}

#[no_mangle]
pub extern "C" fn user_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let mut si = SysInfo::zeroed();
    let r = info(&mut si);
    if r < 0 {
        println!("free: info failed ({})", Dec(r as i64));
        return 1;
    }
    println!("              total        used        free");
    println!("Mem:     {:>8} MiB {:>8} MiB {:>8} MiB",
             Dec(mib(si.total_mem)), Dec(mib(si.used_mem)), Dec(mib(si.free_mem)));
    println!("Tasks: {}  CPUs: {}  Uptime: {} s",
             Dec(si.tasks as i64), Dec(si.cpu_count as i64),
             Dec((si.uptime_ms / 1000) as i64));
    0
}
