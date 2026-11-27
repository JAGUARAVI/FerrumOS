// ping: native ICMP/ICMPv6 reachability probe over SYS_PING (109).
//
// One syscall is one probe; this loop owns the retry count, the interval and
// the statistics so Ctrl-C and `-i` stay visible.  HOST may be a numeric
// IPv4/IPv6 literal, which is used as-is with no lookup at all, or a
// hostname.  A name goes through the userland resolver in `userlib.rs`:
// `/etc/hosts` first (so `localhost` works without a network), then one
// bounded UDP DNS question -- A normally, AAAA for `-6`/`ping6`.  Resolution
// failure is reported before any probe and is never counted as packet loss.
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

/// Address family selection from `-4`, `-6`, `ping6` or the argument shape.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// No flag: a numeric literal decides; a name asks A first.
    Auto,
    V4,
    V6,
}

struct Opts {
    count: u32,
    size: u16,
    size_explicit: bool,
    timeout_ms: u32,
    interval_ms: u32,
    family: Family,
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
    println!("  -6              ICMPv6; a name is resolved with an AAAA question");
    println!("  -4              ICMPv4; a name is resolved with an A question");
    println!("  -h, --help      this help");
    println!();
    println!("HOST is a numeric IPv4/IPv6 literal or a hostname.  A numeric literal is");
    println!("used as-is; a name goes through /etc/hosts and then one bounded UDP DNS");
    println!("question (A, or AAAA with -6): {} attempts x {} ms.", Dec(DNS_ATTEMPTS as i64), Dec(DNS_ATTEMPT_TIMEOUT_MS as i64));
    println!("A name that cannot be resolved exits 2 and is never reported as loss.");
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
    let mut family = if prog.ends_with(b"ping6") { Family::V6 } else { Family::Auto };
    let mut host: Option<&'static [u8]> = None;
    let mut i = 1usize;
    while i < argc {
        let a = unsafe { argv_get(argc, argv, i) }.unwrap_or(b"");
        i += 1;
        if a == b"-6" {
            family = Family::V6;
        } else if a == b"-4" {
            family = Family::V4;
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
        family,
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

/// Print the pre-probe diagnostic for a failed lookup.  This line is what
/// separates "the name does not exist / DNS is down" from packet loss, so it
/// spells out the DNS rcode instead of collapsing everything into one error.
fn resolve_failure(host: &[u8], err: ResolveError) {
    eprintln!("ping: cannot resolve '{}': {}", as_str(host), err.text());
    match err {
        ResolveError::NxDomain => {
            eprintln!("ping: the name does not exist; no probe was sent");
        }
        ResolveError::NoRecord => {
            eprintln!("ping: the name exists but has no record of the requested type");
        }
        ResolveError::Timeout | ResolveError::NoNetwork | ResolveError::NoServer
        | ResolveError::Unreachable => {
            eprintln!("ping: the lookup failed, not the probe; no probe was sent");
        }
        _ => {}
    }
}

/// Format an address for the header and the reply/statistics lines.
fn addr_text(is_v6: bool, addr4: &[u8; 4], addr6: &[u8; 16], out: &mut [u8; 48]) -> usize {
    if is_v6 {
        ipv6_text(addr6, out)
    } else {
        ipv4_text(addr4, out)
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

    // Numeric literals never touch the resolver: they are the address.  A name
    // goes through /etc/hosts and one bounded DNS question (A, or AAAA for
    // -6/ping6), so a name is resolved or refused before the first probe.
    // `-4`/`-6` also constrain a numeric literal: a v4 literal under -6 is a
    // usage error, not a silent ICMPv6 probe of some other address.
    let mut named = false;
    let (is_v6, addr4, addr6) = if let Some(a) = parse_ipv6_literal(host) {
        if opts.family == Family::V4 {
            eprintln!("ping: '{}' is an IPv6 literal but -4 was given", as_str(host));
            return 2;
        }
        (true, [0u8; 4], a)
    } else if let Some(a) = parse_ipv4_literal(host) {
        if opts.family == Family::V6 {
            eprintln!("ping: '{}' is a numeric IPv4 address, not an IPv6 literal", as_str(host));
            eprintln!("ping: use ::1 or an AAAA name for ICMPv6");
            return 2;
        }
        (false, a, [0u8; 16])
    } else if looks_like_ipv4(host) {
        eprintln!("ping: '{}' is not a valid IPv4 address", as_str(host));
        return 2;
    } else if host.contains(&b':') {
        eprintln!("ping: '{}' is not a valid IPv6 literal", as_str(host));
        return 2;
    } else if opts.family == Family::V6 {
        named = true;
        match resolve_host_v6(host, DNS_ATTEMPT_TIMEOUT_MS) {
            Ok(a) => (true, [0u8; 4], a),
            Err(e) => {
                resolve_failure(host, e);
                return 2;
            }
        }
    } else {
        named = true;
        match resolve_host_v4(host, DNS_ATTEMPT_TIMEOUT_MS) {
            Ok(a) => (false, a, [0u8; 16]),
            Err(ResolveError::NoRecord) => {
                // The A question was answered with "no such record, name
                // exists".  Ask AAAA once more so an AAAA-only name gets a
                // specific message instead of a generic lookup failure.
                match resolve_host_v6(host, DNS_ATTEMPT_TIMEOUT_MS) {
                    Ok(a6) => {
                        let mut buf = [0u8; 48];
                        let n = ipv6_text(&a6, &mut buf);
                        let text = core::str::from_utf8(&buf[..n]).unwrap_or("?");
                        eprintln!(
                            "ping: cannot resolve '{}': no IPv4 address (AAAA-only: {})",
                            as_str(host),
                            text
                        );
                        eprintln!("ping: use -6 (or ping6) for the IPv6 address");
                    }
                    Err(_) => {
                        eprintln!(
                            "ping: cannot resolve '{}': no address record (neither A nor AAAA)",
                            as_str(host)
                        );
                    }
                }
                return 2;
            }
            Err(e) => {
                resolve_failure(host, e);
                return 2;
            }
        }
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
    let n = addr_text(is_v6, &addr4, &addr6, &mut abuf);
    let addr = core::str::from_utf8(&abuf[..n]).unwrap_or("?");
    // Linux prints `PING host (host) data(header+data) bytes of data.`, where
    // the parenthesis is the ICMP message size: 8 header bytes + payload for
    // v4, 8 header bytes + 40 fixed ICMPv6/v6 overhead for v6.  For a name the
    // parenthesis holds the address the name resolved to, so the output says
    // which address is actually being probed.
    let title = if named { as_str(host) } else { addr };
    if is_v6 {
        println!(
            "PING6 {} ({}) {}({}) bytes of data.",
            title,
            addr,
            Dec(payload as i64),
            Dec(payload as i64 + 48)
        );
    } else {
        println!(
            "PING {} ({}) {}({}) bytes of data.",
            title,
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
