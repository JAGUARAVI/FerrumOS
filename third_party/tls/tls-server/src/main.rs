//! Static Linux-ABI HTTPS/HTTP fixture used by tests/browser/tls_test.py.
//!
//! It runs inside FerrumOS through the Linux ABI, binds loopback, serves a
//! small set of pages and can emit redirects.  The browser side is the code
//! under test; this fixture only needs to speak TLS with a chosen cert.
//!
//! usage:
//!   tls-server --port N --cert cert.der --key key.der [--tls12]
//!              [--redirect https://.../final] [--downgrade http://.../leak]
//!   tls-server --port N --plain [--redirect ...]
//!
//! Prints TLS-SERVER-READY on stdout and PLAIN-HIT <path> for plain requests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

const OK: &[u8] = b"<html><head><title>TLS-OK</title></head><body><div style=\"background:#2fbf71;height:14px;width:520px\"></div><h1>HTTPS over rustls</h1><p>certificate and host name verified</p></body></html>";
const FINAL: &[u8] = b"<html><head><title>TLS-FINAL</title></head><body><div style=\"background:#2fbf71;height:12px;width:480px\"></div><h1>redirect target</h1></body></html>";
const CHUNKED: &[u8] = b"<html><head><title>TLS-CHUNKED</title></head><body><div style=\"background:#2fbf71;height:12px;width:480px\"></div><p>chunked transfer over TLS</p></body></html>";

#[derive(Default)]
struct Args {
    port: u16,
    cert: String,
    key: String,
    tls12: bool,
    plain: bool,
    redirect: Option<String>,
    downgrade: Option<String>,
}

fn parse_args() -> Args {
    let mut a = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(x) = it.next() {
        match x.as_str() {
            "--port" => a.port = it.next().and_then(|s| s.parse().ok()).unwrap_or(0),
            "--cert" => a.cert = it.next().unwrap_or_default(),
            "--key" => a.key = it.next().unwrap_or_default(),
            "--tls12" => a.tls12 = true,
            "--plain" => a.plain = true,
            "--redirect" => a.redirect = it.next(),
            "--downgrade" => a.downgrade = it.next(),
            _ => {}
        }
    }
    a
}

fn response(path: &str, a: &Args) -> (u16, Option<String>, &'static [u8], bool) {
    if path.starts_with("/redirect") || (a.plain && a.redirect.is_some()) {
        if let Some(to) = &a.redirect {
            return (302, Some(to.clone()), b"", false);
        }
    }
    if path.starts_with("/downgrade") {
        if let Some(to) = &a.downgrade {
            return (302, Some(to.clone()), b"", false);
        }
    }
    if path.starts_with("/chunked") {
        return (200, None, CHUNKED, true);
    }
    if path.starts_with("/final") {
        return (200, None, FINAL, false);
    }
    (200, None, OK, false)
}

fn read_request(stream: &mut impl Read) -> Option<String> {
    // One read is enough for the GET request line.  In particular a plaintext
    // responder on an https:// port receives a TLS ClientHello with no CRLF;
    // waiting for headers there would stall the peer.
    let mut buf = [0u8; 8192];
    let n = match stream.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return None,
    };
    if n == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&buf[..n]);
    let line = text.lines().next().unwrap_or("");
    let path = line.split_whitespace().nth(1).unwrap_or("/");
    Some(path.to_string())
}

fn write_response(stream: &mut impl Write, path: &str, a: &Args) {
    let (status, loc, body, chunked) = response(path, a);
    let reason = if status == 302 { "Found" } else { "OK" };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/html\r\nConnection: close\r\n",
        status, reason
    );
    if let Some(l) = loc {
        head.push_str(&format!("Location: {}\r\n", l));
        head.push_str("Content-Length: 0\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
        return;
    }
    if chunked {
        head.push_str("Transfer-Encoding: chunked\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
        for part in body.chunks(37) {
            let _ = stream.write_all(format!("{:x}\r\n", part.len()).as_bytes());
            let _ = stream.write_all(part);
            let _ = stream.write_all(b"\r\n");
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    } else {
        head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

fn serve_plain(a: Args) {
    let listener = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], a.port))) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("TLS-SERVER-ERROR bind {}: {e}", a.port);
            std::process::exit(1);
        }
    };
    println!("TLS-SERVER-READY port={} mode=plain", a.port);
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    for stream in listener.incoming() {
        let Ok(mut s) = stream else { continue };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(5)));
        if let Some(path) = read_request(&mut s) {
            println!("PLAIN-HIT {}", path);
            let _ = std::io::stdout().flush();
            write_response(&mut s, &path, &a);
        }
    }
}

fn serve_tls(a: Args) {
    let cert = std::fs::read(&a.cert).expect("cert.der");
    let key = std::fs::read(&a.key).expect("key.der");
    let certs = vec![CertificateDer::from(cert)];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(provider);
    let builder = if a.tls12 {
        builder.with_protocol_versions(&[&rustls::version::TLS12])
    } else {
        builder.with_safe_default_protocol_versions()
    };
    let mut cfg = builder
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("cert/key");
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let cfg = Arc::new(cfg);
    let listener = match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], a.port))) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("TLS-SERVER-ERROR bind {}: {e}", a.port);
            std::process::exit(1);
        }
    };
    println!("TLS-SERVER-READY port={} mode=tls tls12={}", a.port, a.tls12);
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    for stream in listener.incoming() {
        let Ok(s) = stream else { continue };
        let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let Ok(conn) = ServerConnection::new(Arc::clone(&cfg)) else { continue };
        let mut tls = StreamOwned::new(conn, s);
        if let Some(path) = read_request(&mut tls) {
            write_response(&mut tls, &path, &a);
        }
    }
}

fn main() {
    let a = parse_args();
    if a.port == 0 {
        eprintln!("usage: tls-server --port N --cert cert.der --key key.der [--tls12] [--plain]");
        std::process::exit(2);
    }
    if a.plain {
        serve_plain(a);
    } else {
        serve_tls(a);
    }
}
