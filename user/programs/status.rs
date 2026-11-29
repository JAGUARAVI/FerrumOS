// status: one live system status report for FerrumOS.
//
// Everything here is read through the native syscall ABI at run time:
// SYS_UNAME, SYS_INFO, SYS_CRED, SYS_SESSION, SYS_MOUNTS, SYS_NETCTL,
// SYS_NETINFO, SYS_PS and SYS_AUDIT.  It is a diagnostic, not a benchmark.
//
// The report deliberately groups what a Linux user normally has to collect
// from uptime, free, df, ip, ps, whoami and journalctl: identity and uptime,
// memory and storage pressure, network and DHCP state, the login session and
// privilege, the busiest tasks and zombies, and recent credential/session
// audit events.  Warnings are derived from those live values, not invented.
//
//   status              ANSI status report
//   status --no-color   plain text (also honors NO_COLOR)
//   status --short      one-line summary
//   status --json       canonical one-line facts
//   status --check      exit 1 when warnings or read failures are present
//   status --help

#![no_std]
#![no_main]

include!("../userlib.rs");

const VERSION: &str = "0.1.3";

const RESET: &[u8] = b"\x1b[0m";
const BOLD: &[u8] = b"\x1b[1m";
const ACCENT: &[u8] = b"\x1b[96m";
const LABEL: &[u8] = b"\x1b[90m";
const VALUE: &[u8] = b"\x1b[97m";
const GREEN: &[u8] = b"\x1b[92m";
const YELLOW: &[u8] = b"\x1b[93m";
const RED: &[u8] = b"\x1b[91m";
const DIM: &[u8] = b"\x1b[90m";

const STATE_UNUSED: u8 = 0;
const STATE_READY: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_BLOCKED: u8 = 3;
const STATE_SLEEPING: u8 = 4;
const STATE_ZOMBIE: u8 = 5;
const STATE_STOPPED: u8 = 6;

const AUDIT_CRED_ATTACH: u32 = 1;
const AUDIT_CRED_SET: u32 = 2;
const AUDIT_CRED_DERIVE: u32 = 3;
const AUDIT_CRED_REVOKE: u32 = 4;
const AUDIT_SESSION_CREATE: u32 = 5;
const AUDIT_SESSION_JOIN: u32 = 6;
const AUDIT_SESSION_LEAVE: u32 = 7;
const AUDIT_USER_BASE: u32 = 0x1000;

fn kind_name(kind: u8) -> &'static [u8] {
    match kind {
        0 => b"memfs",
        1 => b"initrd",
        2 => b"fat32",
        3 => b"ferrumfs2",
        4 => b"devtmpfs",
        _ => b"unknown",
    }
}

fn state_name(state: u8) -> &'static [u8] {
    match state {
        STATE_UNUSED => b"unused",
        STATE_READY => b"ready",
        STATE_RUNNING => b"run",
        STATE_BLOCKED => b"block",
        STATE_SLEEPING => b"sleep",
        STATE_ZOMBIE => b"zombie",
        STATE_STOPPED => b"stop",
        _ => b"?",
    }
}

fn audit_name(kind: u32) -> &'static [u8] {
    match kind {
        AUDIT_CRED_ATTACH => b"cred-attach",
        AUDIT_CRED_SET => b"cred-set",
        AUDIT_CRED_DERIVE => b"cred-derive",
        AUDIT_CRED_REVOKE => b"cred-revoke",
        AUDIT_SESSION_CREATE => b"session-create",
        AUDIT_SESSION_JOIN => b"session-join",
        AUDIT_SESSION_LEAVE => b"session-leave",
        k if k >= AUDIT_USER_BASE => b"user",
        _ => b"other",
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

/// Two-digit field without relying on format width, which the freestanding
/// userlib formatter does not implement.
fn print2(v: u64) {
    let b = [b'0' + ((v / 10) % 10) as u8, b'0' + (v % 10) as u8];
    write_all(1, &b);
}

fn print_hms(secs: u64) {
    print2((secs / 3600) % 24);
    write_all(1, b":");
    print2((secs / 60) % 60);
    write_all(1, b":");
    print2(secs % 60);
}

fn color(on: bool, code: &[u8]) {
    if on {
        write_all(1, code);
    }
}

fn tag(on: bool, level: u8) {
    match level {
        0 => color(on, GREEN),
        1 => color(on, YELLOW),
        2 => color(on, RED),
        _ => color(on, DIM),
    }
    write_all(1, match level {
        0 => b"[ok]  ",
        1 => b"[warn]",
        2 => b"[fail]",
        _ => b"[note]",
    });
    color(on, RESET);
    write_all(1, b" ");
}

fn field(on: bool, label: &[u8]) {
    color(on, LABEL);
    write_all(1, label);
    color(on, RESET);
    color(on, VALUE);
}

fn end_value(on: bool) {
    color(on, RESET);
    write_all(1, b"\n");
}

fn octets(v: [u8; 4]) {
    print!("{}.{}.{}.{}", Dec(v[0] as i64), Dec(v[1] as i64),
           Dec(v[2] as i64), Dec(v[3] as i64));
}

fn mask_bits(mask: u32) -> u32 {
    mask.to_be_bytes().iter().map(|b| b.count_ones()).sum()
}

fn pct(part: u64, whole: u64) -> u64 {
    if whole == 0 { 0 } else { part.saturating_mul(100) / whole }
}

const LOGO_WIDTH: usize = 22;

/// A small isometric iron cube plus the wordmark.  ASCII only, fixed width,
/// so it renders in the 8x16 console font as well as a modern terminal.
const LOGO: [&[u8]; 8] = [
    b"        +---------+",
    b"       /         /|",
    b"      +---------+ |",
    b"      | FERRUM  | |",
    b"      |   Fe    | +",
    b"      | OS 0.1.3|/ ",
    b"      +---------+",
    b" F E R R U M O S",
];

fn logo_at(i: usize) -> &'static [u8] {
    if i < LOGO.len() { LOGO[i] } else { b"" }
}

fn fetch_prefix(on: bool, logo: &[u8]) {
    if logo.is_empty() {
        for _ in 0..LOGO_WIDTH {
            write_all(1, b" ");
        }
        return;
    }
    color(on, ACCENT);
    color(on, BOLD);
    write_all(1, logo);
    color(on, RESET);
    for _ in logo.len()..LOGO_WIDTH {
        write_all(1, b" ");
    }
}

fn fetch_label(on: bool, logo: &[u8], label: &[u8]) {
    fetch_prefix(on, logo);
    color(on, LABEL);
    write_all(1, label);
    color(on, VALUE);
}

fn fetch_text(on: bool, logo: &[u8], text: &[u8]) {
    fetch_prefix(on, logo);
    color(on, VALUE);
    write_all(1, text);
    end_value(on);
}

fn name_of(e: &PsEntry) -> [u8; 32] {
    let mut name = [0u8; 32];
    let mut n = 0usize;
    while n < 32 && e.name[n] != 0 {
        name[n] = e.name[n];
        n += 1;
    }
    name
}

fn name_len(name: &[u8; 32]) -> usize {
    name.iter().position(|&b| b == 0).unwrap_or(32)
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

fn zero_mount() -> MountInfo {
    MountInfo {
        point: [0; 64],
        source: [0; 24],
        kind: 0,
        rw: 0,
        _pad: [0; 2],
        refs: 0,
        free_bytes: 0,
        total_bytes: 0,
    }
}

fn print_mounts(on: bool) {
    let mut out = [zero_mount(); 16];
    let n = mounts(&mut out);
    if n < 0 {
        write_all(1, b"unavailable");
        return;
    }
    for (i, m) in out[..(n as usize).min(out.len())].iter().enumerate() {
        if i > 0 {
            color(on, DIM);
            write_all(1, b" | ");
            color(on, RESET);
        }
        write_all(1, m.point_str());
        write_all(1, b" ");
        write_all(1, kind_name(m.kind));
        write_all(1, if m.rw != 0 { b" rw" } else { b" ro" });
        if m.total_bytes > 0 {
            print!(" {}/{} MiB", Dec((m.free_bytes / (1024 * 1024)) as i64),
                   Dec((m.total_bytes / (1024 * 1024)) as i64));
        }
    }
}

fn json_mounts() {
    let mut out = [zero_mount(); 16];
    let n = mounts(&mut out);
    write_all(1, b"[");
    if n >= 0 {
        for (i, m) in out[..(n as usize).min(out.len())].iter().enumerate() {
            if i > 0 { write_all(1, b","); }
            write_all(1, b"{\"point\":");
            print_json_string(m.point_str());
            write_all(1, b",\"type\":");
            print_json_string(kind_name(m.kind));
            write_all(1, b",\"rw\":");
            write_all(1, if m.rw != 0 { b"true" } else { b"false" });
            write_all(1, b",\"free_mib\":");
            print_u64(m.free_bytes / (1024 * 1024));
            write_all(1, b",\"total_mib\":");
            print_u64(m.total_bytes / (1024 * 1024));
            write_all(1, b"}");
        }
    }
    write_all(1, b"]");
}

fn usage() -> i32 {
    println!("usage: status [--fetch] [--json] [--short] [--check] [--no-color]");
    println!("  One live report for identity, uptime, memory, storage, network,");
    println!("  session/privilege, processes and recent audit events. Values come");
    println!("  from SYS_UNAME/SYS_INFO/SYS_CRED/SYS_SESSION/SYS_MOUNTS/");
    println!("  SYS_NETCTL/SYS_NETINFO/SYS_PS/SYS_AUDIT at run time.");
    println!("  --fetch     neofetch-style logo + live info (alias: fetch)");
    println!("  --short     one summary line");
    println!("  --json      canonical one-line facts");
    println!("  --check     exit 1 when warnings or read failures are present");
    println!("  --no-color  disable ANSI colour (NO_COLOR is honored)");
    0
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut json = false;
    let mut fetch = false;
    let mut short = false;
    let mut check = false;
    let mut ansi = true;
    for i in 1..argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        if a == b"--help" || a == b"-h" {
            return usage();
        } else if a == b"--json" {
            json = true;
        } else if a == b"--fetch" || a == b"--neofetch" || a == b"fetch" {
            fetch = true;
        } else if a == b"--short" {
            short = true;
        } else if a == b"--check" {
            check = true;
        } else if a == b"--no-color" {
            ansi = false;
        } else {
            println!("status: unknown argument (try --help)");
            return 2;
        }
    }
    if env_lookup(b"NO_COLOR").is_some() {
        ansi = false;
    }

    let mut ubuf = [0u8; 128];
    let un = uname(&mut ubuf);
    let uname_s = if un > 0 {
        trim_newline(&ubuf[..un as usize])
    } else {
        b"FerrumOS (uname unavailable)"
    };

    let mut hbuf = [0u8; 64];
    let host = match hostname_get(&mut hbuf) {
        Ok(n) if n > 0 => trim_newline(&hbuf[..n]),
        _ => b"ferrum",
    };

    let mut si = SysInfo::zeroed();
    let info_ok = info(&mut si) >= 0;

    let mut cred = NativeCredV1::zeroed();
    let cred_ok = cred_get(&mut cred) >= 0;

    let mut session = NativeSessionV1::zeroed();
    let have_session = session_get(&mut session) >= 0 && session.id != 0;

    let mut net = NetCtlResp::zeroed();
    let net_ok = netctl_get(&mut net) >= 0 && net.err >= 0;
    let mut ni = NetInfo::zeroed();
    let netinfo_ok = netinfo(&mut ni) >= 0;

    let mut mounts_buf = [zero_mount(); 16];
    let mounts_n = mounts(&mut mounts_buf);
    let mounts_ok = mounts_n >= 0;

    let mut tasks = [PsEntry::zeroed(); 128];
    let ps_n = ps(&mut tasks);
    let ps_ok = ps_n >= 0;

    let mut audit = [NativeAuditEventV1::zeroed(); 64];
    let audit_n = audit_read(&mut audit, 0, 0);

    let mut warnings = 0u32;
    let mut failures = 0u32;
    let mut zombies = 0u32;
    let mut runnable = 0u32;
    let mut top = [(0u64, 0u32, [0u8; 32], 0u8); 3];
    let mut top_n = 0usize;

    if !info_ok {
        failures += 1;
    }
    if !cred_ok {
        failures += 1;
    }
    if !mounts_ok {
        failures += 1;
    }
    if !ps_ok {
        failures += 1;
    }

    if ps_ok {
        for e in &tasks[..(ps_n as usize).min(tasks.len())] {
            if e.state == STATE_UNUSED {
                continue;
            }
            if e.state == STATE_ZOMBIE {
                zombies += 1;
                continue;
            }
            if e.state == STATE_READY || e.state == STATE_RUNNING {
                runnable += 1;
            }
            let name = name_of(e);
            let mut pos = 0usize;
            while pos < top_n && top[pos].0 >= e.cpu_ticks {
                pos += 1;
            }
            if pos < 3 {
                let mut j = top_n.min(2);
                while j > pos {
                    top[j] = top[j - 1];
                    j -= 1;
                }
                top[pos] = (e.cpu_ticks, e.pid, name, e.state);
                if top_n < 3 {
                    top_n += 1;
                }
            }
        }
    }

    let secs = if info_ok { si.uptime_ms / 1000 } else { 0 };
    let days = secs / 86400;
    let hours = (secs / 3600) % 24;
    let mins = (secs / 60) % 60;

    let mut disk_free = 0u64;
    let mut disk_total = 0u64;
    let mut low_disk = false;
    if mounts_ok {
        for m in &mounts_buf[..(mounts_n as usize).min(mounts_buf.len())] {
            if m.total_bytes == 0 {
                continue;
            }
            if m.point_str() == b"/disk" {
                disk_free = m.free_bytes;
                disk_total = m.total_bytes;
            }
            if m.rw != 0 && pct(m.free_bytes, m.total_bytes) < 10 {
                low_disk = true;
            }
        }
    }

    let low_mem = info_ok && si.total_mem > 0 && pct(si.free_mem, si.total_mem) < 10;
    if low_mem {
        warnings += 1;
    }
    if low_disk {
        warnings += 1;
    }
    if zombies > 0 {
        warnings += 1;
    }
    let net_down = net_ok && net.present != 0 && net.link == 0;
    if net_down {
        warnings += 1;
    }
    if net_ok && net.dhcp_failures > 0 {
        warnings += 1;
    }

    let notes = if cred_ok && cred.euid == 0 { 1 } else { 0 }
        + if have_session { 0 } else { 1 };

    if json {
        write_all(1, b"{\"schema\":\"ferrum-status/1\",\"version\":\"");
        write_all(1, VERSION.as_bytes());
        write_all(1, b"\",\"uname\":");
        print_json_string(uname_s);
        write_all(1, b",\"abi\":\"native-v2\",\"uptime_s\":");
        print_u64(secs);
        write_all(1, b",\"cpu_count\":");
        print_u64(if info_ok { si.cpu_count as u64 } else { 0 });
        write_all(1, b",\"tasks\":");
        print_u64(if info_ok { si.tasks as u64 } else { 0 });
        write_all(1, b",\"runnable\":");
        print_u64(runnable as u64);
        write_all(1, b",\"total_mem_mib\":");
        print_u64(if info_ok { si.total_mem / (1024 * 1024) } else { 0 });
        write_all(1, b",\"free_mem_mib\":");
        print_u64(if info_ok { si.free_mem / (1024 * 1024) } else { 0 });
        write_all(1, b",\"uid\":");
        print_u64(if cred_ok { cred.uid as u64 } else { 0 });
        write_all(1, b",\"euid\":");
        print_u64(if cred_ok { cred.euid as u64 } else { 0 });
        write_all(1, b",\"session_id\":");
        print_u64(if have_session { session.id as u64 } else { 0 });
        write_all(1, b",\"zombies\":");
        print_u64(zombies as u64);
        write_all(1, b",\"audit_events\":");
        print_u64(if audit_n > 0 { audit_n as u64 } else { 0 });
        write_all(1, b",\"net\":{\"present\":");
        write_all(1, if (net_ok && net.present != 0) || (netinfo_ok && ni.link != 0) { b"true" } else { b"false" });
        write_all(1, b",\"link\":");
        write_all(1, if (net_ok && net.link != 0) || (!net_ok && netinfo_ok && ni.link != 0) { b"true" } else { b"false" });
        write_all(1, b",\"ip\":\"");
        if net_ok {
            octets(net.ip_octets());
        } else if netinfo_ok {
            octets(ni.ip_octets());
        }
        write_all(1, b"\",\"dhcp\":");
        write_all(1, if net_ok && net.dhcp_leased != 0 { b"true" } else { b"false" });
        write_all(1, b",\"dhcp_failures\":");
        print_u64(if net_ok { net.dhcp_failures as u64 } else { 0 });
        write_all(1, b",\"lease_s\":");
        print_u64(if net_ok { net.lease_remaining_s as u64 } else { 0 });
        write_all(1, b",\"rx_packets\":");
        print_u64(if netinfo_ok { ni.rx_packets } else { 0 });
        write_all(1, b",\"tx_packets\":");
        print_u64(if netinfo_ok { ni.tx_packets } else { 0 });
        write_all(1, b"}");
        write_all(1, b",\"disk_free_mib\":");
        print_u64(disk_free / (1024 * 1024));
        write_all(1, b",\"disk_total_mib\":");
        print_u64(disk_total / (1024 * 1024));
        write_all(1, b",\"mounts\":");
        json_mounts();
        write_all(1, b",\"top\":[");
        for i in 0..top_n {
            if i > 0 { write_all(1, b","); }
            write_all(1, b"{\"pid\":");
            print_u64(top[i].1 as u64);
            write_all(1, b",\"name\":");
            print_json_string(&top[i].2[..name_len(&top[i].2)]);
            write_all(1, b",\"cpu_ticks\":");
            print_u64(top[i].0);
            write_all(1, b",\"state\":");
            print_json_string(state_name(top[i].3));
            write_all(1, b"}");
        }
        write_all(1, b"],\"warnings\":");
        print_u64(warnings as u64);
        write_all(1, b",\"failures\":");
        print_u64(failures as u64);
        write_all(1, b",\"notes\":");
        print_u64(notes as u64);
        write_all(1, b",\"source\":\"syscalls\"}\n");
        return if check && (warnings > 0 || failures > 0) { 1 } else { 0 };
    }

    if fetch {
        fetch_prefix(ansi, LOGO[0]);
        color(ansi, GREEN);
        color(ansi, BOLD);
        if cred_ok && cred.euid == 0 {
            write_all(1, b"root");
        } else if cred_ok {
            print!("uid{}", Dec(cred.euid as i64));
        } else {
            write_all(1, b"user");
        }
        write_all(1, b"@");
        write_all(1, host);
        end_value(ansi);

        fetch_text(ansi, LOGO[1], b"-----------");

        fetch_label(ansi, LOGO[2], b"OS: ");
        write_all(1, uname_s);
        end_value(ansi);

        fetch_text(ansi, LOGO[3], b"Kernel: monolithic Rust | ABI v2");

        fetch_label(ansi, LOGO[4], b"Uptime: ");
        print_hms(secs);
        if info_ok {
            print!(" | {} task{}", Dec(si.tasks as i64),
                   if si.tasks == 1 { "" } else { "s" });
        }
        end_value(ansi);

        fetch_label(ansi, LOGO[5], b"CPU: ");
        if info_ok {
            print!("{}x x86_64 | {} runnable", Dec(si.cpu_count as i64),
                   Dec(runnable as i64));
        } else {
            write_all(1, b"unavailable");
        }
        end_value(ansi);

        fetch_label(ansi, LOGO[6], b"Memory: ");
        if info_ok {
            print!("{} / {} MiB ({} used)",
                   Dec((si.free_mem / (1024 * 1024)) as i64),
                   Dec((si.total_mem / (1024 * 1024)) as i64),
                   Dec(pct(si.total_mem.saturating_sub(si.free_mem), si.total_mem) as i64));
        } else {
            write_all(1, b"unavailable");
        }
        end_value(ansi);

        fetch_label(ansi, LOGO[7], b"Disk: ");
        if disk_total > 0 {
            print!("/disk {} / {} MiB ({} free)",
                   Dec((disk_free / (1024 * 1024)) as i64),
                   Dec((disk_total / (1024 * 1024)) as i64),
                   Dec(pct(disk_free, disk_total) as i64));
        } else {
            write_all(1, b"not mounted");
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(8), b"Display: ");
        if info_ok && si.fb_width > 0 {
            print!("{}x{}x{}", Dec(si.fb_width as i64),
                   Dec(si.fb_height as i64), Dec(si.fb_bpp as i64));
        } else {
            write_all(1, b"console");
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(9), b"Network: ");
        if net_ok {
            write_all(1, if net.link != 0 { b"up " } else { b"down " });
            octets(net.ip_octets());
            print!("/{}", Dec(mask_bits(net.mask) as i64));
            if net.dhcp_leased != 0 {
                print!(" (dhcp {}s)", Dec(net.lease_remaining_s as i64));
            } else {
                write_all(1, b" (static)");
            }
        } else if netinfo_ok {
            write_all(1, if ni.link != 0 { b"up " } else { b"down " });
            octets(ni.ip_octets());
        } else {
            write_all(1, b"no NIC");
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(10), b"Session: ");
        if have_session {
            print!("id={} uid={}", Dec(session.id as i64), Dec(session.uid as i64));
        } else {
            write_all(1, b"serial recovery");
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(11), b"Tasks: ");
        if info_ok {
            print!("{} total | {} zombie{}", Dec(si.tasks as i64),
                   Dec(zombies as i64), if zombies == 1 { "" } else { "s" });
        } else {
            write_all(1, b"unavailable");
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(12), b"Audit: ");
        if audit_n < 0 {
            write_all(1, b"unavailable");
        } else if audit_n == 0 {
            write_all(1, b"0 credential/session events");
        } else {
            let total = (audit_n as usize).min(audit.len());
            let e = &audit[total - 1];
            print!("{} event{} | last ", Dec(audit_n as i64),
                   if audit_n == 1 { "" } else { "s" });
            write_all(1, audit_name(e.kind));
        }
        end_value(ansi);

        fetch_label(ansi, logo_at(13), b"Health: ");
        if warnings == 0 && failures == 0 {
            color(ansi, GREEN);
            write_all(1, b"OK");
            color(ansi, RESET);
        } else if warnings > 0 {
            color(ansi, YELLOW);
            print!("{} warning{}", Dec(warnings as i64),
                   if warnings == 1 { "" } else { "s" });
            color(ansi, RESET);
        } else {
            color(ansi, RED);
            print!("{} failure{}", Dec(failures as i64),
                   if failures == 1 { "" } else { "s" });
            color(ansi, RESET);
        }
        end_value(ansi);

        return if check && (warnings > 0 || failures > 0) { 1 } else { 0 };
    }

    if short {
        color(ansi, ACCENT);
        color(ansi, BOLD);
        write_all(1, b"FerrumOS ");
        write_all(1, VERSION.as_bytes());
        color(ansi, RESET);
        write_all(1, b"  up ");
        print2(hours as u64);
        write_all(1, b":");
        print2(mins as u64);
        write_all(1, b"  ");
        if info_ok {
            print!("{} CPU  {}/{} MiB  {} task{}  ",
                   Dec(si.cpu_count as i64),
                   Dec((si.free_mem / (1024 * 1024)) as i64),
                   Dec((si.total_mem / (1024 * 1024)) as i64),
                   Dec(si.tasks as i64),
                   if si.tasks == 1 { "" } else { "s" });
        }
        if warnings == 0 && failures == 0 {
            color(ansi, GREEN);
            write_all(1, b"OK");
        } else if warnings > 0 {
            color(ansi, YELLOW);
            print!("{} warning{}", Dec(warnings as i64),
                   if warnings == 1 { "" } else { "s" });
        } else {
            color(ansi, RED);
            print!("{} failure{}", Dec(failures as i64),
                   if failures == 1 { "" } else { "s" });
        }
        color(ansi, RESET);
        println!("");
        return if check && (warnings > 0 || failures > 0) { 1 } else { 0 };
    }

    color(ansi, ACCENT);
    color(ansi, BOLD);
    println!("");
    println!("  FERRUMOS STATUS  v{}", VERSION);
    color(ansi, RESET);
    color(ansi, DIM);
    println!("  ------------------------------------------------------------");
    color(ansi, RESET);

    tag(ansi, 0);
    field(ansi, b"identity   ");
    write_all(1, uname_s);
    write_all(1, b"  |  native ABI v2");
    if info_ok {
        print!("  |  {} CPU{}", Dec(si.cpu_count as i64),
               if si.cpu_count == 1 { "" } else { "s" });
    }
    end_value(ansi);

    tag(ansi, 0);
    field(ansi, b"uptime     ");
    if days > 0 {
        print!("{}d ", Dec(days as i64));
    }
    print_hms(secs);
    print!(" ({} s)  |  ", Dec(secs as i64));
    if info_ok {
        print!("{} task{}  |  {} runnable", Dec(si.tasks as i64),
               if si.tasks == 1 { "" } else { "s" },
               Dec(runnable as i64));
    } else {
        write_all(1, b"SYS_INFO unavailable");
    }
    end_value(ansi);

    tag(ansi, if !info_ok { 2 } else if low_mem { 1 } else { 0 });
    field(ansi, b"memory     ");
    if info_ok {
        let used = si.total_mem.saturating_sub(si.free_mem);
        print!("{} MiB total  |  {} MiB free  |  {}% used",
               Dec((si.total_mem / (1024 * 1024)) as i64),
               Dec((si.free_mem / (1024 * 1024)) as i64),
               Dec(pct(used, si.total_mem) as i64));
    } else {
        write_all(1, b"unavailable");
    }
    end_value(ansi);

    tag(ansi, if !mounts_ok { 2 } else if low_disk { 1 } else { 0 });
    field(ansi, b"storage    ");
    if disk_total > 0 {
        print!("/disk {} MiB free of {} MiB ({}% free)",
               Dec((disk_free / (1024 * 1024)) as i64),
               Dec((disk_total / (1024 * 1024)) as i64),
               Dec(pct(disk_free, disk_total) as i64));
    } else {
        write_all(1, b"no /disk mount");
    }
    end_value(ansi);

    tag(ansi, if !mounts_ok { 2 } else { 0 });
    field(ansi, b"mounts     ");
    print_mounts(ansi);
    end_value(ansi);

    tag(ansi, if !net_ok && !netinfo_ok { 3 } else if net_down { 1 } else { 0 });
    field(ansi, b"network    ");
    if net_ok {
        write_all(1, if net.link != 0 { b"up" } else { b"down" });
        write_all(1, b"  |  ");
        octets(net.ip_octets());
        print!("/{}", Dec(mask_bits(net.mask) as i64));
        write_all(1, b"  |  gw ");
        octets(net.gw_octets());
        if net.dhcp_leased != 0 {
            print!("  |  dhcp {} s", Dec(net.lease_remaining_s as i64));
        } else {
            write_all(1, b"  |  static");
        }
    } else if netinfo_ok {
        write_all(1, if ni.link != 0 { b"up" } else { b"down" });
        write_all(1, b"  |  ");
        octets(ni.ip_octets());
        write_all(1, b"  |  netctl unavailable");
    } else {
        write_all(1, b"no NIC / not configured");
    }
    if netinfo_ok {
        print!("  |  rx {} tx {}", Dec(ni.rx_packets as i64),
               Dec(ni.tx_packets as i64));
    }
    if net_ok && net.dhcp_failures > 0 {
        print!("  |  {} dhcp failure{}", Dec(net.dhcp_failures as i64),
               if net.dhcp_failures == 1 { "" } else { "s" });
    }
    end_value(ansi);

    tag(ansi, if !cred_ok { 2 } else if have_session { 0 } else { 3 });
    field(ansi, b"session    ");
    if have_session {
        print!("id={} uid={} leader={} state={}",
               Dec(session.id as i64), Dec(session.uid as i64),
               Dec(session.leader_pid as i64), Dec(session.state as i64));
    } else {
        write_all(1, b"none (serial recovery console)");
    }
    end_value(ansi);

    tag(ansi, if !cred_ok { 2 } else if cred.euid == 0 { 3 } else { 0 });
    field(ansi, b"privilege  ");
    if cred_ok {
        print!("uid={} euid={} gid={} egid={} groups={}",
               Dec(cred.uid as i64), Dec(cred.euid as i64),
               Dec(cred.gid as i64), Dec(cred.egid as i64),
               Dec(cred.ngroups as i64));
        if cred.euid == 0 {
            write_all(1, b"  |  root");
        }
    } else {
        write_all(1, b"cred_get unavailable");
    }
    end_value(ansi);

    tag(ansi, if !ps_ok { 2 } else if zombies > 0 { 1 } else { 0 });
    field(ansi, b"processes  ");
    if ps_ok {
        print!("{} total  |  {} zombie{}  |  busiest: ",
               Dec(if info_ok { si.tasks as i64 } else { ps_n as i64 }),
               Dec(zombies as i64), if zombies == 1 { "" } else { "s" });
        if top_n == 0 {
            write_all(1, b"none");
        }
        for i in 0..top_n {
            if i > 0 { write_all(1, b", "); }
            write_all(1, &top[i].2[..name_len(&top[i].2)]);
            print!("({} ticks)", Dec(top[i].0 as i64));
        }
    } else {
        write_all(1, b"SYS_PS unavailable");
    }
    end_value(ansi);

    let audit_level = if audit_n < 0 { 3 } else { 0 };
    tag(ansi, audit_level);
    field(ansi, b"activity   ");
    if audit_n < 0 {
        write_all(1, b"audit ring unavailable");
    } else if audit_n == 0 {
        write_all(1, b"0 credential/session events buffered");
    } else {
        print!("{} event{} buffered  |  recent: ", Dec(audit_n as i64),
               if audit_n == 1 { "" } else { "s" });
        let start = if audit_n as usize > 3 { audit_n as usize - 3 } else { 0 };
        let total = (audit_n as usize).min(audit.len());
        for i in start..total {
            let e = &audit[i];
            if i > start { write_all(1, b", "); }
            write_all(1, audit_name(e.kind));
            print!("(pid {} uid {})", Dec(e.pid as i64), Dec(e.uid as i64));
        }
    }
    end_value(ansi);

    let health_level = if failures > 0 { 2 } else if warnings > 0 { 1 } else { 0 };
    tag(ansi, health_level);
    field(ansi, b"health     ");
    if warnings == 0 && failures == 0 {
        color(ansi, GREEN);
        write_all(1, b"all checks passed");
        color(ansi, RESET);
        if notes > 0 {
            print!("  |  {} note{}", Dec(notes as i64),
                   if notes == 1 { "" } else { "s" });
        }
    } else {
        print!("{} warning{}, {} failure{}",
               Dec(warnings as i64), if warnings == 1 { "" } else { "s" },
               Dec(failures as i64), if failures == 1 { "" } else { "s" });
    }
    end_value(ansi);

    if warnings > 0 || failures > 0 {
        color(ansi, YELLOW);
        println!("  attention");
        color(ansi, RESET);
        if !info_ok {
            println!("    - SYS_INFO unavailable (memory/task counters incomplete)");
        }
        if !cred_ok {
            println!("    - SYS_CRED unavailable (identity incomplete)");
        }
        if !mounts_ok {
            println!("    - SYS_MOUNTS unavailable (storage pressure unknown)");
        }
        if !ps_ok {
            println!("    - SYS_PS unavailable (process health unknown)");
        }
        if low_mem {
            println!("    - memory below 10% free");
        }
        if low_disk {
            println!("    - a writable filesystem is below 10% free");
        }
        if zombies > 0 {
            println!("    - zombie task(s) waiting for a parent");
        }
        if net_down {
            println!("    - network interface present but link is down");
        }
        if net_ok && net.dhcp_failures > 0 {
            println!("    - DHCP attempt(s) failed");
        }
    }

    color(ansi, DIM);
    println!("  live values from SYS_* syscalls; `status --json` is the machine form");
    color(ansi, RESET);
    println!("");
    if check && (warnings > 0 || failures > 0) { 1 } else { 0 }
}
