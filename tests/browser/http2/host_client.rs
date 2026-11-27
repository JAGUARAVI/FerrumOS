// Host-only integration runner for the production user/browser/http2.rs.
//
// It replaces the TLS socket with a plain TCP socket so the frame/HPACK
// state machine can be exercised quickly against tests/browser/http2's
// Python origin.  ALPN, rustls and the browser UI are covered by the QEMU
// test instead.  Built by tests/browser/http2/host_h2_test.py.

extern crate alloc;

use std::io::{Read, Write};
use std::net::TcpStream;

mod util {
    pub fn trim(mut s: &[u8]) -> &[u8] {
        while !s.is_empty() && matches!(s[0], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[1..];
        }
        while !s.is_empty() && matches!(s[s.len() - 1], b' ' | b'\t' | b'\r' | b'\n') {
            s = &s[..s.len() - 1];
        }
        s
    }

    pub fn eq_ci(a: &[u8], b: &[u8]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b.iter())
                .all(|(x, y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
    }
}

mod net {
    pub const PROTO_H1: u8 = 1;
    pub const PROTO_H2: u8 = 2;
}

// http2.rs decodes `content-encoding` through the shared gzip module.  Supply
// the same bounded scratch-mmap shim the real browser exports at crate root.
#[path = "../../../user/browser/gzip.rs"]
mod gzip;

static mut GZ_ARENA: [u8; 4 * 1024 * 1024] = [0; 4 * 1024 * 1024];

#[allow(dead_code)]
fn mmap(len: usize, _p: u32) -> isize {
    assert!(len <= unsafe { GZ_ARENA.len() });
    unsafe { core::ptr::addr_of_mut!(GZ_ARENA) as isize }
}

#[path = "../../../user/browser/hpack_tables.rs"]
mod hpack_tables;

#[path = "../../../user/browser/http2.rs"]
mod http2;

struct Sock(TcpStream);

impl http2::Io for Sock {
    fn send_all(&mut self, data: &[u8]) -> bool {
        self.0.write_all(data).is_ok()
    }

    fn recv(&mut self, out: &mut [u8]) -> isize {
        match self.0.read(out) {
            Ok(0) => 0,
            Ok(n) => n as isize,
            Err(e) if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => -2,
            Err(_) => -1,
        }
    }

    fn take_error(&mut self) -> Option<(u8, [u8; 200], usize)> {
        None
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("usage: host_client HOST PORT PATH");
        std::process::exit(2);
    }
    let host = args[1].as_bytes();
    let port: u16 = args[2].parse().unwrap();
    let path = args[3].as_bytes();
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let mut sock = Sock(stream);
    let mut body = vec![0u8; 1200 * 1024];
    let out = http2::get(&mut sock, host, port, path, false, &mut body);
    let n = out.response.body_len.min(300);
    println!(
        "status={} err={} body={} ct={} loc={} msg={}",
        out.response.status,
        out.err,
        out.response.body_len,
        String::from_utf8_lossy(out.response.content_type()),
        String::from_utf8_lossy(out.response.location()),
        String::from_utf8_lossy(out.message())
    );
    println!(
        "bodytext={}",
        String::from_utf8_lossy(&body[..n.min(out.response.body_len)])
            .replace('\n', " ")
    );
}
