// fragtest: ring-3 UDP datagram probe for the IPv4 fragmentation milestone.
//
// Usage: run /bin/fragtest <host> <port> <bytes>
//
// Sends one patterned UDP datagram of <bytes> and verifies that the echoed
// reply is exactly the same length and content.  The host test runs a UDP echo
// server; with <bytes> above the Ethernet MTU the guest must fragment the
// request and reassemble the fragmented reply.  Prints FRAGTEST-OK and exits 0
// on success.
#![no_std]
#![no_main]

include!("../userlib.rs");

fn parse_ipv4(bytes: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut part = 0usize;
    let mut value: u32 = 0;
    let mut digits = 0usize;
    for &b in bytes {
        if b == b'.' {
            if part >= 3 || digits == 0 || value > 255 {
                return None;
            }
            out[part] = value as u8;
            part += 1;
            value = 0;
            digits = 0;
        } else if b.is_ascii_digit() {
            value = value * 10 + (b - b'0') as u32;
            digits += 1;
            if digits > 3 || value > 255 {
                return None;
            }
        } else {
            return None;
        }
    }
    if part != 3 || digits == 0 || value > 255 {
        return None;
    }
    out[3] = value as u8;
    Some(out)
}

fn parse_usize(bytes: &[u8]) -> Option<usize> {
    if bytes.is_empty() || bytes.len() > 6 {
        return None;
    }
    let mut v: usize = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as usize;
    }
    Some(v)
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    if argc < 4 {
        println!("usage: fragtest <host> <port> <bytes>");
        return 2;
    }
    let host = unsafe { argv_get(argc, argv, 1) }.unwrap_or(b"");
    let port = unsafe { argv_get(argc, argv, 2) }
        .and_then(parse_usize)
        .unwrap_or(0);
    let size = unsafe { argv_get(argc, argv, 3) }
        .and_then(parse_usize)
        .unwrap_or(0);
    let Some(ip) = parse_ipv4(host) else {
        println!("fragtest: bad IPv4 address");
        return 2;
    };
    if port == 0 || port > 65535 || !(8..=8184).contains(&size) {
        println!("fragtest: bad port or size");
        return 2;
    }

    let fd = socket(AF_INET, SOCK_DGRAM, 0);
    if fd < 3 {
        println!("fragtest: socket -> {}", Dec(fd as i64));
        return 1;
    }
    let addr = SockAddrIn::new(ip, port as u16);
    let r = connect(fd as usize, &addr);
    if r != 0 {
        println!("fragtest: connect -> {}", Dec(r as i64));
        close(fd as usize);
        return 1;
    }

    let mut payload = [0u8; 8192];
    for (i, b) in payload[..size].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(13).wrapping_add(7);
    }
    let sent = send(fd as usize, &payload[..size], 0);
    if sent != size as isize {
        println!("fragtest: send {} of {}", Dec(sent as i64), Dec(size as i64));
        close(fd as usize);
        return 1;
    }
    println!("FRAGTEST-SENT {}", Dec(size as i64));

    let mut reply = [0u8; 8192];
    let got = recv(fd as usize, &mut reply[..size], 0);
    close(fd as usize);
    if got != size as isize {
        println!("fragtest: recv -> {}", Dec(got as i64));
        return 1;
    }
    for i in 0..size {
        if reply[i] != payload[i] {
            println!("fragtest: payload mismatch at {}", Dec(i as i64));
            return 1;
        }
    }
    println!("FRAGTEST-RECV {}", Dec(got as i64));
    println!("FRAGTEST-OK");
    0
}
