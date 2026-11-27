// Host-only probe: production ferrum-tls + production http2 client against a
// REAL site, using the compiled-in webpki root store (no --ca).  Proves root
// currency, chain handling and ALPN without QEMU.
//
// Built ad hoc by tools in this worktree; not shipped.

extern crate alloc;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

#[allow(dead_code)]
mod util {
    pub struct Buf<const N: usize> {
        pub d: [u8; N],
        pub n: usize,
    }
    impl<const N: usize> Buf<N> {
        pub const fn new() -> Self {
            Buf { d: [0; N], n: 0 }
        }
        pub fn push(&mut self, b: u8) {
            if self.n < N {
                self.d[self.n] = b;
                self.n += 1;
            }
        }
        pub fn push_str(&mut self, s: &str) {
            self.push_bytes(s.as_bytes());
        }
        pub fn push_bytes(&mut self, s: &[u8]) {
            for &b in s {
                self.push(b);
            }
        }
        pub fn u64(&mut self, v: u64) {
            let mut tmp = [0u8; 20];
            let mut n = 0usize;
            let mut x = v;
            if x == 0 {
                tmp[0] = b'0';
                n = 1;
            } else {
                while x > 0 {
                    tmp[n] = b'0' + (x % 10) as u8;
                    x /= 10;
                    n += 1;
                }
            }
            while n > 0 {
                n -= 1;
                self.push(tmp[n]);
            }
        }
        pub fn as_bytes(&self) -> &[u8] {
            &self.d[..self.n]
        }
    }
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

struct Io {
    tls: ferrum_tls::TlsConn,
    err: Option<(u8, [u8; 200], usize)>,
}

impl http2::Io for Io {
    fn send_all(&mut self, data: &[u8]) -> bool {
        self.tls.write_all(data).is_ok()
    }
    fn recv(&mut self, out: &mut [u8]) -> isize {
        match self.tls.read(out) {
            Ok(n) => n as isize,
            Err(e) => {
                let mut m = [0u8; 200];
                let msg = e.message();
                let n = msg.len().min(m.len());
                m[..n].copy_from_slice(&msg[..n]);
                self.err = Some((e.kind, m, n));
                -1
            }
        }
    }
    fn take_error(&mut self) -> Option<(u8, [u8; 200], usize)> {
        self.err.take()
    }
}

fn tls_send(fd: usize, ptr: *const u8, len: usize) -> isize {
    let s = unsafe { &mut *(fd as *mut TcpStream) };
    let data = unsafe { std::slice::from_raw_parts(ptr, len) };
    match s.write(data) {
        Ok(n) => n as isize,
        Err(_) => -1,
    }
}

fn tls_recv(fd: usize, ptr: *mut u8, len: usize) -> isize {
    let s = unsafe { &mut *(fd as *mut TcpStream) };
    let data = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
    match s.read(data) {
        Ok(n) => n as isize,
        Err(_) => -1,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: real_site HOST PATH");
        std::process::exit(2);
    }
    let host = args[1].clone();
    let path = args[2].as_bytes();
    ferrum_tls::set_time(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs());
    ferrum_tls::set_rng(|buf| {
        let mut f = std::fs::File::open("/dev/urandom").unwrap();
        f.read_exact(buf).is_ok()
    });
    let addrs: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 443))
        .expect("dns")
        .collect();
    println!("dns {} -> {:?}", host, addrs);
    let mut stream = None;
    for a in &addrs {
        if let Ok(s) = TcpStream::connect(a) {
            stream = Some(s);
            break;
        }
    }
    let stream = stream.expect("connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(30)))
        .unwrap();
    let leaked: &'static mut TcpStream = Box::leak(Box::new(stream));
    let fd = leaked as *mut TcpStream as usize;
    let mut tls = match ferrum_tls::TlsConn::connect(fd, host.as_bytes(), tls_send, tls_recv) {
        Ok(t) => t,
        Err(e) => {
            println!("TLS FAILED: {}", String::from_utf8_lossy(e.message()));
            std::process::exit(1);
        }
    };
    println!(
        "tlsver={} alpn={}",
        tls.protocol_version(),
        tls.alpn_protocol()
            .map(|p| String::from_utf8_lossy(p).into_owned())
            .unwrap_or_else(|| "none".into())
    );
    let mut body = vec![0u8; 1200 * 1024];
    let mut io = Io { tls, err: None };
    let out = http2::get(&mut io, host.as_bytes(), 443, path, true, &mut body);
    let text = String::from_utf8_lossy(&body[..out.response.body_len.min(400)]).replace('\n', " ");
    println!(
        "status={} err={} body={} ct={} msg={}",
        out.response.status,
        out.err,
        out.response.body_len,
        String::from_utf8_lossy(out.response.content_type()),
        String::from_utf8_lossy(out.message())
    );
    println!("bodytext={text}");
    io.tls.close();
}
