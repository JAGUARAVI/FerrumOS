// Host-only full-stack runner: production user/browser/http2.rs over the
// production third_party/tls ferrum-tls transport, with host sockets standing
// in for the kernel SYS_SOCKET calls.  It proves TLS record handling, ALPN h2,
// HPACK and large HEADERS/DATA against the Python origin without QEMU.
//
// Built by tests/browser/http2/host_tls_test.py.

extern crate alloc;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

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
    if args.len() < 5 {
        eprintln!("usage: host_tls_client CA HOST PORT PATH [EXPECT]");
        std::process::exit(2);
    }
    let ca = std::fs::read(&args[1]).expect("ca.der");
    let host = args[2].clone();
    let port: u16 = args[3].parse().expect("port");
    let path = args[4].as_bytes();
    let expect: usize = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(0);
    assert!(ferrum_tls::add_root_der(&ca));
    ferrum_tls::set_time(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs());
    ferrum_tls::set_rng(|buf| {
        let mut f = std::fs::File::open("/dev/urandom").unwrap();
        f.read_exact(buf).is_ok()
    });
    let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let leaked: &'static mut TcpStream = Box::leak(Box::new(stream));
    let fd = leaked as *mut TcpStream as usize;
    let mut tls = match ferrum_tls::TlsConn::connect(fd, host.as_bytes(), tls_send, tls_recv) {
        Ok(t) => t,
        Err(e) => {
            println!(
                "status=0 err=255 body=0 ct= loc= msg=tls:{}",
                String::from_utf8_lossy(e.message())
            );
            println!("bodytext=");
            return;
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
    let out = http2::get(&mut io, host.as_bytes(), port, path, true, &mut body);
    let n = out.response.body_len.min(300).min(body.len());
    println!(
        "status={} err={} body={} ct={} loc={} msg={}",
        out.response.status,
        out.err,
        out.response.body_len,
        String::from_utf8_lossy(out.response.content_type()),
        String::from_utf8_lossy(out.response.location()),
        String::from_utf8_lossy(out.message())
    );
    let mut text = String::from_utf8_lossy(&body[..n]).replace('\n', " ");
    if expect != 0 && out.response.body_len < expect {
        text.push_str(" [SHORT]");
    }
    println!("bodytext={text}");
    io.tls.close();
}
