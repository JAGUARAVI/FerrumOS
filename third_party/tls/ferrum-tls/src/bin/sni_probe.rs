//! Host-only probe for the exact transport used by the FerrumOS browser.
//! It proves that a DNS server name is sent as SNI, verified against the
//! certificate and that the rustls/rustls-rustcrypto path works with the same
//! CA injection as the browser.  Not part of the freestanding build.
//!
//! usage: sni_probe <ca.der> <sni-host> <ip:port>

use std::io::Read;
use std::os::fd::AsRawFd;
use std::time::{SystemTime, UNIX_EPOCH};

extern "C" {
    fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
    fn recv(fd: i32, buf: *mut u8, len: usize, flags: i32) -> isize;
}

fn snd(fd: usize, p: *const u8, n: usize) -> isize {
    unsafe { send(fd as i32, p, n, 0) }
}
fn rcv(fd: usize, p: *mut u8, n: usize) -> isize {
    unsafe { recv(fd as i32, p, n, 0) }
}
fn rng(buf: &mut [u8]) -> bool {
    let mut f = match std::fs::File::open("/dev/urandom") {
        Ok(f) => f,
        Err(_) => return false,
    };
    f.read_exact(buf).is_ok()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: sni_probe <ca.der> <sni-host> <ip:port>");
        std::process::exit(2);
    }
    let ca = std::fs::read(&args[1]).expect("ca.der");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    ferrum_tls::set_rng(rng);
    ferrum_tls::set_time(now);
    assert!(ferrum_tls::add_root_der(&ca), "add_root_der before config");
    let sock = std::net::TcpStream::connect(&args[3]).expect("tcp connect");
    let fd = sock.as_raw_fd() as usize;
    let mut t = match ferrum_tls::TlsConn::connect(fd, args[2].as_bytes(), snd, rcv) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("TLS connect failed: {:?}", e);
            std::process::exit(3);
        }
    };
    eprintln!("sni_probe: handshake ok, TLS1.{}", t.protocol_version());
    t.write_all(
        format!("GET / HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", args[2]).as_bytes(),
    )
    .unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match t.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) => {
                eprintln!("TLS read failed: {:?}", e);
                std::process::exit(4);
            }
        }
    }
    let text = String::from_utf8_lossy(&out);
    if !text.contains("SNI-OK") {
        eprintln!("unexpected response: {text}");
        std::process::exit(5);
    }
    println!("SNI-PROBE-PASS");
}
