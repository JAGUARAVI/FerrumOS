// larp: a deterministic, honest "LARP report" built from live kernel facts.
//
// The joke is the tone, not the data.  Every number in the default report is
// read from a native syscall (uname/info/mounts/session/ps) at run time.  The
// only fixed strings are the evidence pointers (test target names).  There is
// no randomness, no benchmark estimate and no invented hardware: run it twice
// on the same boot and the only field that changes is uptime.
//
// Usage:
//   larp            human-readable report
//   larp --json     one-line canonical facts for tests/automation
//   larp --help

#![no_std]
#![no_main]

include!("../userlib.rs");

const VERSION: &str = "0.1.3";

fn kind_name(kind: u8) -> &'static [u8] {
    match kind {
        0 => b"memfs",
        2 => b"fat32",
        3 => b"ferrumfs2",
        4 => b"devtmpfs",
        _ => b"unknown",
    }
}

fn trim_newline(s: &[u8]) -> &[u8] {
    let mut n = s.len();
    while n > 0 && (s[n - 1] == b'\n' || s[n - 1] == b'\r') {
        n -= 1;
    }
    &s[..n]
}

fn print_u64(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    if v == 0 {
        write_all(1, b"0");
        return;
    }
    while v != 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    write_all(1, &buf[i..]);
}

fn print_mounts(sep: &[u8]) {
    let zero = MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    };
    let mut out = [zero; 16];
    let n = mounts(&mut out);
    if n < 0 {
        write_all(1, b"unavailable");
        return;
    }
    for (i, m) in out[..(n as usize).min(out.len())].iter().enumerate() {
        if i > 0 {
            write_all(1, sep);
        }
        write_all(1, m.point_str());
        write_all(1, b" ");
        write_all(1, kind_name(m.kind));
        write_all(1, if m.rw != 0 { b" rw" } else { b" ro" });
    }
}

fn print_json_string(s: &[u8]) {
    write_all(1, b"\"");
    for &b in s {
        match b {
            b'"' => { write_all(1, b"\\\""); }
            b'\\' => { write_all(1, b"\\\\"); }
            b'\n' => { write_all(1, b"\\n"); }
            0x20..=0x7e => { write_all(1, &[b]); }
            _ => { write_all(1, b"?"); }
        }
    }
    write_all(1, b"\"");
}

fn json_mounts() {
    let zero = MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    };
    let mut out = [zero; 16];
    let n = mounts(&mut out);
    write_all(1, b"[");
    if n >= 0 {
        for (i, m) in out[..(n as usize).min(out.len())].iter().enumerate() {
            if i > 0 {
                write_all(1, b",");
            }
            write_all(1, b"{\"point\":");
            print_json_string(m.point_str());
            write_all(1, b",\"type\":");
            print_json_string(kind_name(m.kind));
            write_all(1, b",\"rw\":");
            write_all(1, if m.rw != 0 { b"true" } else { b"false" });
            write_all(1, b"}");
        }
    }
    write_all(1, b"]");
}

fn usage() -> i32 {
    println!("usage: larp [--json]");
    println!("  Prints a deterministic report of live kernel facts.");
    println!("  No fabricated benchmarks, no imaginary hardware.");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut json = false;
    if argc > 1 {
        let a = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
        if a == b"--help" || a == b"-h" {
            return usage();
        }
        if a == b"--json" {
            json = true;
        } else {
            println!("larp: unknown argument (try --help)");
            return 2;
        }
    }

    let mut ubuf = [0u8; 128];
    let un = uname(&mut ubuf);
    let uname_s = if un > 0 {
        trim_newline(&ubuf[..un as usize])
    } else {
        b"FerrumOS (uname unavailable)"
    };

    let mut si = SysInfo::zeroed();
    let info_ok = info(&mut si) >= 0;

    let mut session = NativeSessionV1::zeroed();
    let sess_rc = session_get(&mut session);
    let have_session = sess_rc >= 0 && session.id != 0;

    let secs = if info_ok { si.uptime_ms / 1000 } else { 0 };
    let days = secs / 86400;
    let hours = (secs / 3600) % 24;
    let mins = (secs / 60) % 60;

    if json {
        write_all(1, b"{\"schema\":\"ferrum-larp/1\",\"version\":\"");
        write_all(1, VERSION.as_bytes());
        write_all(1, b"\",\"uname\":");
        print_json_string(uname_s);
        write_all(1, b",\"abi\":\"native-v2\",\"legacy_abi\":\"int-0x80\"");
        write_all(1, b",\"uptime_s\":");
        print_u64(secs);
        write_all(1, b",\"cpu_count\":");
        print_u64(if info_ok { si.cpu_count as u64 } else { 0 });
        write_all(1, b",\"tasks\":");
        print_u64(if info_ok { si.tasks as u64 } else { 0 });
        write_all(1, b",\"total_mem_mib\":");
        print_u64(if info_ok { si.total_mem / (1024 * 1024) } else { 0 });
        write_all(1, b",\"free_mem_mib\":");
        print_u64(if info_ok { si.free_mem / (1024 * 1024) } else { 0 });
        write_all(1, b",\"session_id\":");
        print_u64(if have_session { session.id as u64 } else { 0 });
        write_all(1, b",\"session_leader_pid\":");
        print_u64(if have_session { session.leader_pid as u64 } else { 0 });
        write_all(1, b",\"mounts\":");
        json_mounts();
        write_all(1, b",\"fabricated_metrics\":0,\"evidence\":[\"make test\",\"make test-larp\",\"docs/MEDIA.md\",\"docs/PERFORMANCE.md\"]}\n");
        return 0;
    }

    println!("");
    println!("  ______                     __  ____  _____");
    println!(" / ____/__  ______________  / |/ / / / __/");
    println!("/ /_  / _ \\/ ___/ ___/ __ \\/    / /_/ /\\ \\");
    println!("/ __/ /  __/ /  / /  / / / / /|  / __  /___/");
    println!("/_/    \\___/_/  /_/  /_/ /_/_/ |_/_/ /_//____/");
    println!("        F E R R U M O S   L A R P   R E P O R T   v{}", VERSION);
    println!("  ------------------------------------------------------------");
    println!("  threat model ......... adversarial, but fictional");
    print!("  kernel ............... ");
    write_all(1, uname_s);
    println!("");
    println!("  native ABI ........... v2 syscall (v1 int 0x80 legacy)");
    print!("  uptime ............... ");
    if days > 0 {
        print!("{}d ", Dec(days as i64));
    }
    println!("{:02}:{:02}:{:02} ({} s)", Dec(hours as i64), Dec(mins as i64),
             Dec((secs % 60) as i64), Dec(secs as i64));
    print!("  silicon .............. ");
    if info_ok {
        println!("{} CPUs, {} MiB RAM, {} MiB free", Dec(si.cpu_count as i64),
                 Dec((si.total_mem / (1024 * 1024)) as i64),
                 Dec((si.free_mem / (1024 * 1024)) as i64));
    } else {
        println!("SYS_INFO unavailable");
    }
    print!("  tasks ................ ");
    if info_ok {
        print!("{} alive", Dec(si.tasks as i64));
    } else {
        print!("unknown");
    }
    println!(" (posers: 0)");
    print!("  session .............. ");
    if have_session {
        println!("id={} uid={} leader={} state={}", Dec(session.id as i64),
                 Dec(session.uid as i64), Dec(session.leader_pid as i64),
                 Dec(session.state as i64));
    } else {
        println!("none (recovery console; kernel is still real)");
    }
    print!("  mounts ............... ");
    print_mounts(b" | ");
    println!("");
    println!("  evidence ............. make test | make test-larp");
    println!("                         docs/MEDIA.md | docs/PERFORMANCE.md");
    println!("  fabricated metrics ... 0 (every value above came from a syscall)");
    println!("  vibe ................. cyberpunk, but reproducible");
    println!("  verdict .............. CERTIFIED NON-LARP: no imaginary benchmarks");
    println!("");
    0
}
