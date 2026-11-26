// settings: native FerrumOS settings CLI.
//
// Persists `/disk/etc/ferrum/settings.conf` (key=value, atomic tmp+rename) and
// applies the runtime pieces through the native ABI only:
//   * SYS_HOSTNAME (103)      initial UTS nodename
//   * SYS_NETCTL  (102)       GET status, bounded DHCP, SET static
//
// The Settings GUI shares `user/settings_core.rs` and the same userlib
// wrappers/keys.  There is no authentication boundary in M1; the serial
// console and desktop run as root.
#![no_std]
#![no_main]

include!("../userlib.rs");
include!("../settings_core.rs");

fn err_name(e: isize) -> &'static [u8] {
    match e {
        EINVAL => b"EINVAL",
        ENOMEM => b"ENOMEM",
        ENOENT => b"ENOENT",
        EBADF => b"EBADF",
        EFAULT => b"EFAULT",
        EAGAIN => b"EAGAIN",
        ENOSYS => b"ENOSYS",
        ETIMEDOUT => b"ETIMEDOUT",
        EACCES => b"EACCES",
        ENODEV => b"ENODEV",
        ENETDOWN => b"ENETDOWN",
        _ => b"error",
    }
}

fn print_err(what: &str, e: isize) {
    print!("settings: {}: errno {} ", what, Dec(e as i64));
    write_all(1, err_name(e));
    write_all(1, b"\n");
}

fn print_ip(ip: u32) {
    let mut b = [0u8; 16];
    let n = format_ip(ip, &mut b);
    write_all(1, &b[..n]);
}

fn print_resp(r: &NetCtlResp) {
    if r.present == 0 {
        println!("net: no supported NIC");
        return;
    }
    print!("net: link {}", if r.link != 0 { "up" } else { "down" });
    print!(", ip ");
    print_ip(r.ip);
    print!("/{}", Dec(prefix_for_mask(r.mask) as i64));
    print!(", gw ");
    print_ip(r.gw);
    print!(", dns ");
    print_ip(r.dns);
    println!();
    print!("net: source ");
    match r.source {
        NETCTL_SOURCE_DHCP => println!("dhcp"),
        NETCTL_SOURCE_STATIC => println!("static"),
        _ => println!("none"),
    }
    if r.dhcp_leased != 0 {
        print!("net: dhcp leased from ");
        print_ip(r.dhcp_server);
        println!(", {}s remaining", Dec(r.lease_remaining_s as i64));
    }
    println!(
        "net: dhcp attempts {}, failures {}",
        Dec(r.dhcp_attempts as i64),
        Dec(r.dhcp_failures as i64)
    );
}

fn prefix_for_mask(mask: u32) -> u8 {
    let mut p = 0u8;
    let mut m = mask;
    while m & 0x8000_0000 != 0 {
        p += 1;
        m <<= 1;
    }
    p
}

fn live_hostname(out: &mut [u8; 64]) -> usize {
    match hostname_get(out) {
        Ok(n) => n,
        Err(_) => {
            out[0] = b'?';
            1
        }
    }
}

fn usage() -> i32 {
    println!("usage: settings show");
    println!("       settings get <key>");
    println!("       settings set <key> <value>");
    println!("       settings hostname <name>");
    println!("       settings net dhcp");
    println!("       settings net static <ip/prefix> <gw> [dns]");
    println!("       settings theme <name>");
    println!("       settings desktop tiling on|off");
    println!("       settings about");
    println!("       settings apply");
    println!("keys: hostname net.mode net.ip net.prefix net.gw net.dns theme");
    println!("      desktop.tiling");
    1
}

fn cmd_show() -> i32 {
    let load = load_settings();
    println!("settings: /disk/etc/ferrum/settings.conf");
    if load.found {
        if load.truncated {
            println!("store: loaded (truncated at {} bytes)", Dec(SETTINGS_MAX_BYTES as i64));
        } else {
            println!("store: loaded");
        }
    } else {
        println!("store: defaults (settings.conf not present or unreadable)");
    }
    let s = load.settings;
    print!("hostname=");
    write_all(1, s.hostname());
    println!();
    print!("net.mode=");
    write_all(1, s.mode_name());
    println!();
    print!("net.ip=");
    print_ip(s.ip);
    println!();
    println!("net.prefix={}", Dec(s.prefix as i64));
    print!("net.gw=");
    print_ip(s.gw);
    println!();
    print!("net.dns=");
    print_ip(s.dns);
    println!();
    print!("theme=");
    write_all(1, s.theme());
    println!();
    print!("desktop.tiling=");
    write_all(1, if s.desktop_tiling { b"on" } else { b"off" });
    println!();
    let mut hn = [0u8; 64];
    let n = live_hostname(&mut hn);
    print!("runtime hostname=");
    write_all(1, &hn[..n]);
    println!();
    let mut r = NetCtlResp::zeroed();
    let e = netctl_get(&mut r);
    if e < 0 {
        print_err("netctl GET", e);
        return 1;
    }
    print_resp(&r);
    0
}

fn cmd_get(key: &[u8]) -> i32 {
    let s = load_settings().settings;
    let mut out = [0u8; 128];
    match s.get(key, &mut out) {
        Some(n) => {
            write_all(1, &out[..n]);
            write_all(1, b"\n");
            0
        }
        None => {
            print!("settings: unknown key '");
            write_all(1, key);
            write_all(1, b"'\n");
            1
        }
    }
}

fn cmd_set(key: &[u8], value: &[u8]) -> i32 {
    let mut s = load_settings().settings;
    if !s.set(key, value) {
        print!("settings: invalid value for '");
        write_all(1, key);
        write_all(1, b"'\n");
        return 1;
    }
    let e = save_settings(&s);
    if e < 0 {
        print_err("save", e);
        return 1;
    }
    print!("settings: ");
    write_all(1, key);
    write_all(1, b"=");
    write_all(1, value);
    println!(" saved");
    0
}

fn cmd_hostname(name: &[u8]) -> i32 {
    if !valid_hostname(name) {
        println!("settings: invalid hostname (1..64 of [A-Za-z0-9._-])");
        return 1;
    }
    let mut s = load_settings().settings;
    if !s.set(b"hostname", name) {
        return 1;
    }
    let e = save_settings(&s);
    if e < 0 {
        print_err("save", e);
        return 1;
    }
    let e = hostname_set(name);
    if e < 0 {
        print_err("hostname apply", e);
        return 1;
    }
    print!("settings: hostname ");
    write_all(1, name);
    println!(" applied");
    0
}

fn dhcp_with_retry(out: &mut NetCtlResp) -> isize {
    // A boot/link DHCP attempt can still own the exchange for a few hundred
    // milliseconds under TCG; wait it out instead of reporting a spurious
    // failure.
    let mut last = 0isize;
    for _ in 0..10 {
        last = netctl_dhcp(5000, out);
        if last != EAGAIN {
            return last;
        }
        sleep(200);
    }
    last
}

fn cmd_net_dhcp() -> i32 {
    let mut s = load_settings().settings;
    if !s.set(b"net.mode", b"dhcp") {
        return 1;
    }
    let e = save_settings(&s);
    if e < 0 {
        print_err("save", e);
        return 1;
    }
    let mut r = NetCtlResp::zeroed();
    let e = dhcp_with_retry(&mut r);
    if e < 0 {
        print_err("DHCP", e);
        return 1;
    }
    println!("settings: net.mode=dhcp saved");
    print_resp(&r);
    0
}

fn split_cidr(spec: &[u8]) -> Option<(&[u8], u8)> {
    let pos = spec.iter().position(|&b| b == b'/')?;
    let _ip = parse_ipv4(&spec[..pos])?;
    let prefix = parse_prefix(&spec[pos + 1..])?;
    if !(1..=32).contains(&prefix) {
        return None;
    }
    Some((&spec[..pos], prefix))
}

fn cmd_net_static(spec: &[u8], gw: &[u8], dns: Option<&[u8]>) -> i32 {
    let Some((ip_text, prefix)) = split_cidr(spec) else {
        println!("settings: expected <ip/prefix>, e.g. 192.168.1.20/24");
        return 1;
    };
    let Some(ip) = parse_ipv4(ip_text) else {
        println!("settings: invalid IPv4 address");
        return 1;
    };
    let Some(gw_ip) = parse_ipv4(gw) else {
        println!("settings: invalid gateway");
        return 1;
    };
    let dns_ip = match dns {
        Some(v) => match parse_ipv4(v) {
            Some(ip) => ip,
            None => {
                println!("settings: invalid DNS address");
                return 1;
            }
        },
        None => 0,
    };
    if ip == 0 || gw_ip == 0 {
        println!("settings: address and gateway must be non-zero");
        return 1;
    }
    if !valid_static_ipv4(ip, ipv4_mask(prefix), gw_ip, dns_ip) {
        println!("settings: static values must be unicast with a contiguous mask");
        return 1;
    }
    let mut s = load_settings().settings;
    let mut pbuf = [0u8; 2];
    let plen = push_dec(prefix as u32, &mut pbuf, 0);
    if !s.set(b"net.mode", b"static")
        || !s.set(b"net.ip", ip_text)
        || !s.set(b"net.prefix", &pbuf[..plen])
        || !s.set(b"net.gw", gw)
        || !s.set(b"net.dns", dns.unwrap_or(b"0.0.0.0"))
    {
        println!("settings: static network values rejected");
        return 1;
    }
    let e = save_settings(&s);
    if e < 0 {
        print_err("save", e);
        return 1;
    }
    let mut r = NetCtlResp::zeroed();
    let e = netctl_set(
        ip.to_be_bytes(),
        prefix,
        gw_ip.to_be_bytes(),
        dns_ip.to_be_bytes(),
        &mut r,
    );
    if e < 0 {
        print_err("static apply", e);
        return 1;
    }
    println!("settings: net.mode=static saved");
    print_resp(&r);
    0
}

fn cmd_theme(name: &[u8]) -> i32 {
    let mut s = load_settings().settings;
    if !s.set(b"theme", name) {
        println!("settings: invalid theme (1..32 printable ASCII)");
        return 1;
    }
    let e = save_settings(&s);
    if e < 0 {
        print_err("save", e);
        return 1;
    }
    print!("settings: theme ");
    write_all(1, name);
    println!(" saved");
    0
}

fn cmd_about() -> i32 {
    println!("FerrumOS settings");
    println!("native ABI v2 (syscall); SYS_NETCTL=102, SYS_HOSTNAME=103");
    println!("store: /disk/etc/ferrum/settings.conf (key=value, mode 0644)");
    println!("keys: hostname net.mode net.ip net.prefix net.gw net.dns theme");
    println!("net drivers: e1000/e1000e, virtio-net, RTL8139 (polled, one NIC)");
    println!("security: no authenticated settings daemon; serial/desktop are root");
    0
}

fn cmd_apply() -> i32 {
    let load = load_settings();
    if !load.found {
        println!("settings: no settings.conf - applying defaults");
    }
    let s = load.settings;
    let mut failed = false;
    let e = hostname_set(s.hostname());
    if e < 0 {
        print_err("hostname apply", e);
        failed = true;
    } else {
        print!("apply: hostname ");
        write_all(1, s.hostname());
        println!();
    }
    if s.net_mode == NET_MODE_STATIC {
        let mut r = NetCtlResp::zeroed();
        let e = netctl_set(
            s.ip.to_be_bytes(),
            s.prefix,
            s.gw.to_be_bytes(),
            s.dns.to_be_bytes(),
            &mut r,
        );
        if e < 0 {
            print_err("static apply", e);
            failed = true;
        } else {
            print!("apply: net.mode=static ");
            print_resp(&r);
        }
    } else {
        let mut r = NetCtlResp::zeroed();
        let e = dhcp_with_retry(&mut r);
        if e < 0 {
            print_err("DHCP apply", e);
            failed = true;
        } else {
            print!("apply: net.mode=dhcp ");
            print_resp(&r);
        }
    }
    if failed {
        1
    } else {
        println!("apply: OK");
        0
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let a1 = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    match a1 {
        b"show" if argc == 2 => cmd_show(),
        b"get" if argc == 3 => cmd_get(unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"")),
        b"set" if argc == 4 => cmd_set(
            unsafe { argv_get(argc, argv, 2) }.unwrap_or(b""),
            unsafe { argv_get(argc, argv, 3) }.unwrap_or(b""),
        ),
        b"hostname" if argc == 3 => {
            cmd_hostname(unsafe { argv_get(argc, argv, 2) }.unwrap_or(b""))
        }
        b"net" if argc >= 3 => {
            let sub = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"");
            if sub == b"dhcp" && argc == 3 {
                cmd_net_dhcp()
            } else if sub == b"static" && (argc == 5 || argc == 6) {
                let spec = unsafe { argv_get(argc, argv, 3) }.unwrap_or(b"");
                let gw = unsafe { argv_get(argc, argv, 4) }.unwrap_or(b"");
                let dns = if argc == 6 {
                    unsafe { argv_get(argc, argv, 5) }
                } else {
                    None
                };
                cmd_net_static(spec, gw, dns)
            } else {
                usage()
            }
        }
        b"theme" if argc == 3 => {
            cmd_theme(unsafe { argv_get(argc, argv, 2) }.unwrap_or(b""))
        }
        // `settings desktop tiling on|off` -- the same key the Appearance
        // pane toggles, so a serial-only session can set it without a GUI.
        b"desktop" if argc == 4 => {
            let what = unsafe { argv_get(argc, argv, 2) }.unwrap_or(b"");
            let val = unsafe { argv_get(argc, argv, 3) }.unwrap_or(b"");
            if what != b"tiling" {
                usage()
            } else {
                cmd_set(b"desktop.tiling", val)
            }
        }
        b"about" if argc == 2 => cmd_about(),
        b"apply" if argc == 2 => cmd_apply(),
        _ => usage(),
    }
}
