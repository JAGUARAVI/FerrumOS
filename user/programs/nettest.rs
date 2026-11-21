// nettest: ring-3 proof of the FerrumOS v0.3 networking syscalls.
//
//   33 socket  34 connect  35 send  36 recv  37 resolve  38 netinfo
//
// Usage: run /bin/nettest [host-http-port]
// It checks netinfo, DNS, then performs a real HTTP GET through a TCP socket
// and prints the response body. Prints "NETTEST OK" and exits 0 on success.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_port(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || bytes.len() > 5 {
        return None;
    }
    let mut v: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as u32;
    }
    if v == 0 || v > 65535 {
        None
    } else {
        Some(v as u16)
    }
}

fn print_ipv4(ip: [u8; 4]) {
    println!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    println!("nettest: pid={} argc={}", getpid(), argc);
    let mut pass = 0u32;
    let mut fail = 0u32;

    // ---- syscall 38: netinfo -------------------------------------------
    let mut info = NetInfo::zeroed();
    let r = netinfo(&mut info);
    let ip = info.ip_octets();
    let ok = r == 0 && info.link != 0 && ip == [10, 0, 2, 15] && info.mac != [0; 6];
    println!(
        "  [{}] netinfo: link={} ip={}.{}.{}.{} mac={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        if ok { "ok" } else { "FAIL" },
        info.link,
        ip[0], ip[1], ip[2], ip[3],
        info.mac[0], info.mac[1], info.mac[2], info.mac[3], info.mac[4], info.mac[5]
    );
    if ok { pass += 1 } else { fail += 1 }

    // ---- syscall 37: resolve -------------------------------------------
    match resolve_ipv4(b"example.com") {
        Ok(ip) => {
            print!("  [ok] resolve: example.com -> ");
            print_ipv4(ip);
            println!();
            pass += 1;
        }
        Err(e) => {
            // QEMU forwards 10.0.2.3 to the host resolver; a sandbox without
            // DNS makes this a warning rather than a stack failure.
            println!("  [warn] resolve: example.com failed with {}", Dec(e as i64));
        }
    }

    // ---- syscalls 33/34/35/36: TCP HTTP GET -----------------------------
    let mut port: u16 = 8000;
    if argc > 1 {
        if let Some(a) = unsafe { argv_get(argc, argv, 1) } {
            if let Some(p) = parse_port(a) {
                port = p;
            }
        }
    }
    let fd = socket(AF_INET, SOCK_STREAM, 0);
    if fd < 3 {
        println!("  [FAIL] socket() returned {}", Dec(fd as i64));
        println!("NETTEST FAIL");
        return 1;
    }
    println!("  [ok] socket: fd={}", Dec(fd as i64));
    pass += 1;

    let addr = SockAddrIn::new([10, 0, 2, 2], port);
    let r = connect(fd as usize, &addr);
    if r != 0 {
        println!("  [FAIL] connect(10.0.2.2:{}) -> {}", Dec(port as i64), Dec(r as i64));
        close(fd as usize);
        println!("NETTEST FAIL");
        return 1;
    }
    println!("  [ok] connect: 10.0.2.2:{}", Dec(port as i64));
    pass += 1;

    let req = b"GET / HTTP/1.1\r\nHost: 10.0.2.2\r\nConnection: close\r\nUser-Agent: FerrumOS-nettest\r\n\r\n";
    let sent = send(fd as usize, req, 0);
    if sent <= 0 {
        println!("  [FAIL] send -> {}", Dec(sent as i64));
        close(fd as usize);
        println!("NETTEST FAIL");
        return 1;
    }
    println!("  [ok] send: {} bytes", Dec(sent as i64));
    pass += 1;

    let mut buf = [0u8; 2048];
    let mut total = 0usize;
    loop {
        if total >= buf.len() {
            break;
        }
        let n = recv(fd as usize, &mut buf[total..], 0);
        if n <= 0 {
            if n < 0 && total == 0 {
                println!("  [FAIL] recv -> {}", Dec(n as i64));
                fail += 1;
            }
            break;
        }
        total += n as usize;
    }
    close(fd as usize);
    if total == 0 {
        println!("  [FAIL] recv: empty response");
        fail += 1;
    } else {
        println!("  [ok] recv: {} bytes", Dec(total as i64));
        pass += 1;
        let body = &buf[..total];
        write_all(1, b"  --- HTTP response ---\n");
        write_all(1, body);
        if body.last() != Some(&b'\n') {
            write_all(1, b"\n");
        }
        let text = core::str::from_utf8(body).unwrap_or("");
        if text.contains("FERUM-NET-OK") {
            println!("  [ok] body contains FERUM-NET-OK");
            pass += 1;
        } else {
            println!("  [FAIL] body does not contain FERUM-NET-OK");
            fail += 1;
        }
        if text.contains(" 200 ") || text.starts_with("HTTP/1.1 200") || text.starts_with("HTTP/1.0 200") {
            println!("  [ok] HTTP 200 status");
            pass += 1;
        } else {
            println!("  [FAIL] no HTTP 200 status line");
            fail += 1;
        }
    }

    println!("nettest: {} passed, {} failed", pass, fail);
    if fail == 0 {
        println!("NETTEST OK");
        0
    } else {
        println!("NETTEST FAIL");
        1
    }
}
