// ping: native ICMP/ICMPv6 reachability probe over SYS_PING (109).
//
// One syscall is one probe; this loop owns the retry count, the interval and
// the statistics so Ctrl-C and `-i` stay visible.  HOST must be a numeric
// IPv4 or IPv6 literal: no userland resolver is linked into this command, and
// treating a name as an address would fabricate a destination.
//
// Honest limits, mirrored from the kernel ABI:
//   * RTT resolution is 1 ms (the kernel clock is the 1 kHz PIT), so a fast
//     reply prints `time=0 ms` and no sub-millisecond digit is ever shown.
//   * The receive path does not record the reply TTL / IPv6 hop limit, so the
//     reply line prints `ttl=?` / `hlim=?` instead of the kernel shell's
//     hardcoded `ttl=64` (a literal, not a measurement).
//   * Reply acceptance is `(seq, payload_len, payload tag)`; the ICMP
//     identifier and reply source are not checked yet, so this is not
//     spoof-resistant.
//   * There is no `-I` source pinning beyond what the route selects, no
//     arbitrary payload injection, no flood and no broadcast/multicast.
#![no_std]
#![no_main]

include!("../userlib.rs");

const DEFAULT_COUNT: u32 = 4;
const DEFAULT_SIZE: u16 = PING_DEFAULT_PAYLOAD;
const DEFAULT_TIMEOUT_MS: u32 = PING_DEFAULT_TIMEOUT_MS;
const DEFAULT_INTERVAL_MS: u32 = 1000;
const MAX_INTERVAL_MS: u32 = 60_000;
const MAX_COUNT: u32 = 65_535;

struct Opts {
    count: u32,
    size: u16,
    size_explicit: bool,
    timeout_ms: u32,
    interval_ms: u32,
    v6: bool,
    host: &'static [u8],
}

fn as_str(b: &[u8]) -> &str {
    core::str::from_utf8(b).unwrap_or("?")
}

fn usage() {
    println!("usage: ping [-c count] [-s size] [-W timeout_ms] [-i interval_ms] [-6] HOST");
    println!("  -c count        probes to send (default 4, 1..={})", Dec(MAX_COUNT as i64));
    println!("  -s size         ICMP data bytes (default 32, 8..=8192; IPv6 is fixed at 32)");
    println!("  -W timeout_ms   per-probe wait (default 1000; kernel clamps 50..=10000)");
    println!("  -i interval_ms  delay between probes (default 1000, 0..=60000)");
    println!("  -6              ICMPv6; HOST must be an IPv6 literal");
    println!("  -h, --help      this help");
    println!();
    println!("HOST must be a numeric IPv4 or IPv6 literal: ping has no name resolver");
    println!("and rejects a hostname instead of guessing an address.");
    println!("RTT resolution is 1 ms (PIT HZ=1000): a fast reply prints time=0 ms and");
    println!("no sub-millisecond digits are ever printed.");
    println!("TTL/hop limit are not reported by this stack, so the reply line prints");
    println!("ttl=? / hlim=? rather than a fabricated 64.");
    println!("The probe is kernel-mediated: no -I source pinning, no arbitrary");
    println!("payload, no flood mode, no broadcast/multicast.");
}

fn parse_u32(b: &[u8]) -> Option<u32> {
    if b.is_empty() || b.len() > 10 {
        return None;
    }
    let mut v: u32 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u32)?;
    }
    Some(v)
}

fn looks_like_ipv4(b: &[u8]) -> bool {
    !b.is_empty() && b.iter().all(|&c| c.is_ascii_digit() || c == b'.')
}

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

fn hex_group(tok: &[u8]) -> Option<u16> {
    if tok.is_empty() || tok.len() > 4 {
        return None;
    }
    let mut v: u16 = 0;
    for &c in tok {
        let d = match c {
            b'0'..=b'9' => (c - b'0') as u16,
            b'a'..=b'f' => (c - b'a' + 10) as u16,
            b'A'..=b'F' => (c - b'A' + 10) as u16,
            _ => return None,
        };
        v = (v << 4) | d;
    }
    Some(v)
}

fn parse_v6_part(part: &[u8], words: &mut [u16; 8], count: &mut usize) -> Option<()> {
    if part.is_empty() {
        return Some(());
    }
    let mut rest = part;
    loop {
        let mut end = rest.len();
        for (i, &c) in rest.iter().enumerate() {
            if c == b':' {
                end = i;
                break;
            }
        }
        let tok = &rest[..end];
        if tok.is_empty() {
            return None;
        }
        if tok.iter().any(|&c| c == b'.') {
            // An embedded IPv4 tail is legal only as the final component.
            if end != rest.len() || *count + 2 > 8 {
                return None;
            }
            let v4 = parse_ipv4(tok)?;
            words[*count] = u16::from_be_bytes([v4[0], v4[1]]);
            words[*count + 1] = u16::from_be_bytes([v4[2], v4[3]]);
            *count += 2;
        } else {
            if *count >= 8 {
                return None;
            }
            words[*count] = hex_group(tok)?;
            *count += 1;
        }
        if end == rest.len() {
            break;
        }
        rest = &rest[end + 1..];
    }
    Some(())
}

/// Parse an IPv6 literal.  Scope IDs (`%eth0`) are rejected: NDP uses the
/// interface the route picks, and accepting a zone would be misleading.
fn parse_ipv6(s: &[u8]) -> Option<[u8; 16]> {
    if s.is_empty() || s.len() > 45 || s.contains(&b'%') {
        return None;
    }
    let mut words = [0u16; 8];
    let mut count = 0usize;
    let mut double_colon = None;
    let mut i = 0usize;
    while i + 1 < s.len() {
        if s[i] == b':' && s[i + 1] == b':' {
            double_colon = Some(i);
            break;
        }
        i += 1;
    }
    if let Some(idx) = double_colon {
        let tail = &s[idx + 2..];
        if tail.windows(2).any(|w| w == b"::") {
            return None;
        }
        let mut head_words = [0u16; 8];
        let mut head_count = 0usize;
        parse_v6_part(&s[..idx], &mut head_words, &mut head_count)?;
        let mut tail_words = [0u16; 8];
        let mut tail_count = 0usize;
        parse_v6_part(tail, &mut tail_words, &mut tail_count)?;
        // `::` must stand for at least one zero group.
        if head_count + tail_count >= 8 {
            return None;
        }
        words[..head_count].copy_from_slice(&head_words[..head_count]);
        words[8 - tail_count..].copy_from_slice(&tail_words[..tail_count]);
    } else {
        parse_v6_part(s, &mut words, &mut count)?;
        if count != 8 {
            return None;
        }
    }
    let mut out = [0u8; 16];
    for (i, w) in words.iter().enumerate() {
        out[i * 2..i * 2 + 2].copy_from_slice(&w.to_be_bytes());
    }
    Some(out)
}

fn hex4(out: &mut [u8], pos: &mut usize, v: u16) {
    let mut started = false;
    for shift in [12u32, 8, 4, 0] {
        let d = ((v >> shift) & 0xf) as u8;
        if d != 0 || started || shift == 0 {
            out[*pos] = if d < 10 { b'0' + d } else { b'a' + d - 10 };
            *pos += 1;
            started = true;
        }
    }
}

/// Format an IPv6 address with `::` compression of the longest zero run,
/// matching the kernel's own display.
fn ipv6_text(addr: &[u8; 16], out: &mut [u8]) -> usize {
    let mut words = [0u16; 8];
    for i in 0..8 {
        words[i] = u16::from_be_bytes([addr[i * 2], addr[i * 2 + 1]]);
    }
    let mut best_start = 0usize;
    let mut best_len = 0usize;
    let mut i = 0usize;
    while i < 8 {
        if words[i] == 0 {
            let start = i;
            while i < 8 && words[i] == 0 {
                i += 1;
            }
            if i - start > best_len {
                best_start = start;
                best_len = i - start;
            }
        } else {
            i += 1;
        }
    }
    let mut pos = 0usize;
    if best_len >= 2 {
        for j in 0..best_start {
            if j != 0 {
                out[pos] = b':';
                pos += 1;
            }
            hex4(out, &mut pos, words[j]);
        }
        out[pos] = b':';
        out[pos + 1] = b':';
        pos += 2;
        let end = best_start + best_len;
        for j in end..8 {
            if j != end {
                out[pos] = b':';
                pos += 1;
            }
            hex4(out, &mut pos, words[j]);
        }
    } else {
        for (j, w) in words.iter().enumerate() {
            if j != 0 {
                out[pos] = b':';
                pos += 1;
            }
            hex4(out, &mut pos, *w);
        }
    }
    pos
}

fn ipv4_text(ip: &[u8; 4], out: &mut [u8]) -> usize {
    let mut pos = 0usize;
    for (i, v) in ip.iter().enumerate() {
        if i != 0 {
            out[pos] = b'.';
            pos += 1;
        }
        let mut tmp = [0u8; 3];
        let mut n = 0usize;
        let mut x = *v as u32;
        if x == 0 {
            tmp[0] = b'0';
            n = 1;
        }
        while x > 0 {
            tmp[n] = b'0' + (x % 10) as u8;
            x /= 10;
            n += 1;
        }
        for j in (0..n).rev() {
            out[pos] = tmp[j];
            pos += 1;
        }
    }
    pos
}

fn parse_args(argc: usize, argv: *const *const u8) -> Option<Opts> {
    let mut count = DEFAULT_COUNT;
    let mut size = DEFAULT_SIZE;
    let mut size_explicit = false;
    let mut timeout_ms = DEFAULT_TIMEOUT_MS;
    let mut interval_ms = DEFAULT_INTERVAL_MS;
    let prog = unsafe { argv_get(argc, argv, 0) }.unwrap_or(b"ping");
    let mut v6 = prog.ends_with(b"ping6");
    let mut host: Option<&'static [u8]> = None;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        i += 1;
        if a == b"-6" {
            v6 = true;
        } else if a == b"-4" {
            v6 = false;
        } else if a == b"-h" || a == b"--help" {
            usage();
            exit(0);
        } else if a == b"--" {
            if let Some(h) = unsafe { argv_get(argc, argv, i) } {
                if host.is_some() {
                    eprintln!("ping: extra operand '{}'", as_str(h));
                    return None;
                }
                host = Some(h);
                i += 1;
            }
        } else if a == b"-c" || a == b"-s" || a == b"-W" || a == b"-i" {
            let Some(v) = (unsafe { argv_get(argc, argv, i) }) else {
                eprintln!("ping: option {} requires a value", as_str(a));
                return None;
            };
            i += 1;
            let Some(n) = parse_u32(v) else {
                eprintln!("ping: invalid value '{}' for {}", as_str(v), as_str(a));
                return None;
            };
            if a == b"-c" {
                if n < 1 || n > MAX_COUNT {
                    eprintln!("ping: count must be 1..={}", Dec(MAX_COUNT as i64));
                    return None;
                }
                count = n;
            } else if a == b"-s" {
                size_explicit = true;
                if n > u16::MAX as u32 {
                    eprintln!("ping: payload must be 8..=8192 bytes (0 = default 32)");
                    return None;
                }
                // 0 is the kernel's "use the default" sentinel; apply the same
                // rule here so the two layers cannot disagree.
                size = if n == 0 { DEFAULT_SIZE } else { n as u16 };
            } else if a == b"-W" {
                if n > MAX_INTERVAL_MS {
                    eprintln!("ping: timeout must be 0..={} ms (0 = default 1000)", Dec(MAX_INTERVAL_MS as i64));
                    return None;
                }
                // The kernel treats 0 as 1000 and clamps 50..=10000; forwarding
                // the value keeps one clamping rule, not two.
                timeout_ms = n;
            } else {
                if n > MAX_INTERVAL_MS {
                    eprintln!("ping: interval must be 0..={} ms", Dec(MAX_INTERVAL_MS as i64));
                    return None;
                }
                interval_ms = n;
            }
        } else if a.len() > 1 && a[0] == b'-' && a != b"--" {
            eprintln!("ping: unknown option '{}'", as_str(a));
            return None;
        } else if host.is_some() {
            eprintln!("ping: extra operand '{}'", as_str(a));
            return None;
        } else {
            host = Some(a);
        }
    }
    let host = host?;
    Some(Opts {
        count,
        size,
        size_explicit,
        timeout_ms,
        interval_ms,
        v6,
        host,
    })
}

fn probe_line(is_v6: bool, addr: &str, resp: &PingResp, seq: u32) {
    // The stack does not record the received TTL / hop limit, so the field is
    // printed as an explicit unknown.  Never print a fabricated 64.
    if is_v6 {
        println!(
            "{} bytes from {}: icmp6_seq={} hlim=? time={} ms",
            Dec(resp.payload_len as i64),
            addr,
            Dec(seq as i64),
            Dec(resp.rtt_ms as i64)
        );
    } else {
        println!(
            "{} bytes from {}: icmp_seq={} ttl=? time={} ms",
            Dec(resp.payload_len as i64),
            addr,
            Dec(seq as i64),
            Dec(resp.rtt_ms as i64)
        );
    }
}

#[no_mangle]
pub extern "C" fn user_main(argc: usize, argv: *const *const u8) -> i32 {
    let Some(opts) = parse_args(argc, argv) else {
        usage();
        return 2;
    };
    let host = opts.host;
    if host.is_empty() {
        eprintln!("ping: empty host");
        usage();
        return 2;
    }

    let v4 = parse_ipv4(host);
    let v6addr = parse_ipv6(host);
    let (is_v6, addr4, addr6) = if opts.v6 {
        let Some(a) = v6addr else {
            eprintln!("ping: '{}' is not a valid IPv6 literal", as_str(host));
            return 2;
        };
        (true, [0u8; 4], a)
    } else if let Some(a) = v4 {
        (false, a, [0u8; 16])
    } else if let Some(a) = v6addr {
        (true, [0u8; 4], a)
    } else {
        if looks_like_ipv4(host) {
            eprintln!("ping: '{}' is not a valid IPv4 address", as_str(host));
        } else if host.contains(&b':') {
            eprintln!("ping: '{}' is not a valid IPv6 literal", as_str(host));
        } else {
            eprintln!(
                "ping: no userland resolver: '{}' is not a numeric address",
                as_str(host)
            );
            eprintln!("ping: use a dotted-quad IPv4 or an IPv6 literal");
        }
        return 2;
    };

    let payload = if is_v6 {
        if opts.size_explicit && opts.size != PING_DEFAULT_PAYLOAD {
            eprintln!(
                "ping: ICMPv6 payload is fixed at {} bytes on this stack",
                Dec(PING_DEFAULT_PAYLOAD as i64)
            );
            return 2;
        }
        PING_DEFAULT_PAYLOAD
    } else {
        if opts.size < PING_MIN_PAYLOAD || opts.size > PING_MAX_PAYLOAD {
            eprintln!("ping: payload must be 8..=8192 bytes");
            return 2;
        }
        opts.size
    };

    let mut abuf = [0u8; 48];
    let n = if is_v6 {
        ipv6_text(&addr6, &mut abuf)
    } else {
        ipv4_text(&addr4, &mut abuf)
    };
    let addr = core::str::from_utf8(&abuf[..n]).unwrap_or("?");
    // Linux prints `PING host (host) data(header+data) bytes of data.`, where
    // the parenthesis is the ICMP message size: 8 header bytes + payload for
    // v4, 8 header bytes + 40 fixed ICMPv6/v6 overhead for v6.
    if is_v6 {
        println!(
            "PING6 {} ({}) {}({}) bytes of data.",
            addr,
            addr,
            Dec(payload as i64),
            Dec(payload as i64 + 48)
        );
    } else {
        println!(
            "PING {} ({}) {}({}) bytes of data.",
            addr,
            addr,
            Dec(payload as i64),
            Dec(payload as i64 + 28)
        );
    }

    let start = uptime();
    let mut sent = 0u32;
    let mut received = 0u32;
    let mut rtt_min = u32::MAX;
    let mut rtt_max = 0u32;
    let mut rtt_sum = 0u64;
    let mut seq = 1u32;
    while seq <= opts.count {
        let req = if is_v6 {
            PingReq::echo_v6(addr6, seq as u16, opts.timeout_ms)
        } else {
            PingReq::echo_v4(addr4, seq as u16, payload, opts.timeout_ms)
        };
        let mut resp = PingResp::zeroed();
        let r = ping_probe(&req, &mut resp);
        // A rejected request means this kernel's ABI is not the one this
        // binary was built against; that is not packet loss, so it is a
        // usage/other error (exit 2) with the response's own reason.
        if r == EINVAL
            || resp.version != PING_VERSION
            || resp.size != core::mem::size_of::<PingResp>() as u32
        {
            eprintln!(
                "ping: kernel rejected the probe request (native errno {}: {})",
                Dec(r as i64),
                resp.reason()
            );
            return 2;
        }
        sent += 1;
        if resp.ok() {
            received += 1;
            rtt_sum += resp.rtt_ms as u64;
            if resp.rtt_ms < rtt_min {
                rtt_min = resp.rtt_ms;
            }
            if resp.rtt_ms > rtt_max {
                rtt_max = resp.rtt_ms;
            }
            probe_line(is_v6, addr, &resp, seq);
        } else if is_v6 {
            eprintln!("ping: icmp6_seq={}: {}", Dec(seq as i64), resp.reason());
        } else {
            eprintln!("ping: icmp_seq={}: {}", Dec(seq as i64), resp.reason());
        }
        seq += 1;
        if seq <= opts.count && opts.interval_ms > 0 {
            sleep(opts.interval_ms as u64);
        }
    }
    let elapsed = uptime().saturating_sub(start);

    let loss = if sent == 0 {
        0
    } else {
        (sent - received) * 100 / sent
    };
    if is_v6 {
        println!("--- {} ping6 statistics ---", addr);
    } else {
        println!("--- {} ping statistics ---", addr);
    }
    println!(
        "{} packets transmitted, {} received, {}% packet loss, time {}ms",
        Dec(sent as i64),
        Dec(received as i64),
        Dec(loss as i64),
        Dec(elapsed as i64)
    );
    if received > 0 {
        // Whole milliseconds only: the kernel clock is 1 kHz, so a decimal
        // here would be invented precision.
        let avg = rtt_sum / received as u64;
        println!(
            "rtt min/avg/max = {}/{}/{} ms",
            Dec(rtt_min as i64),
            Dec(avg as i64),
            Dec(rtt_max as i64)
        );
        0
    } else {
        1
    }
}
