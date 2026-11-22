//! FerrumOS TLS transport: rustls 0.23 with the RustCrypto provider.
//!
//! The crate is `no_std` + `alloc`; the final browser supplies the global
//! allocator, the CSPRNG hook (`set_rng`) and the wall clock (`set_time`).
//! It deliberately uses rustls' unbuffered API so no `std` shim is needed.
#![no_std]

extern crate alloc;

use alloc::borrow::ToOwned;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use rustls::client::UnbufferedClientConnection;
use rustls::unbuffered::{
    AppDataRecord, ConnectionState, EncodeError, UnbufferedStatus,
};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

pub const E_CERT: u8 = 1;
pub const E_PROTOCOL: u8 = 2;
pub const E_IO: u8 = 3;
pub const E_RANDOM: u8 = 4;
pub const E_TIME: u8 = 5;
pub const E_MEMORY: u8 = 6;
pub const E_CONFIG: u8 = 7;

const IN_CAP: usize = 128 * 1024;
const OUT_CAP: usize = 32 * 1024;
const PLAIN_CAP: usize = 256 * 1024;
const MAX_STEPS: usize = 4096;

type SendFn = fn(usize, *const u8, usize) -> isize;
type RecvFn = fn(usize, *mut u8, usize) -> isize;
type RngFn = fn(&mut [u8]) -> bool;

#[derive(Clone, Copy)]
pub struct TlsError {
    pub kind: u8,
    msg: [u8; 240],
    msg_len: usize,
}

impl TlsError {
    pub fn new(kind: u8, msg: &[u8]) -> Self {
        let mut e = TlsError {
            kind,
            msg: [0; 240],
            msg_len: 0,
        };
        let n = msg.len().min(e.msg.len() - 1);
        e.msg[..n].copy_from_slice(&msg[..n]);
        e.msg_len = n;
        e
    }

    pub fn message(&self) -> &[u8] {
        &self.msg[..self.msg_len]
    }
}

impl core::fmt::Debug for TlsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::str::from_utf8(self.message()).unwrap_or("TLS error"))
    }
}

static RNG_HOOK: AtomicUsize = AtomicUsize::new(0);
static WALL_SECONDS: AtomicU64 = AtomicU64::new(0);
static CONFIG: AtomicPtr<ClientConfig> = AtomicPtr::new(core::ptr::null_mut());

struct ExtraRoots(UnsafeCell<Vec<Vec<u8>>>);
// SAFETY: the browser is single-threaded; roots are appended before the
// immutable config is built, and `add_root_der` refuses afterwards.
unsafe impl Sync for ExtraRoots {}
static EXTRA_ROOTS: ExtraRoots = ExtraRoots(UnsafeCell::new(Vec::new()));

/// Install the kernel-CSPRNG bridge.  Must be called before connecting.
pub fn set_rng(f: RngFn) {
    RNG_HOOK.store(f as usize, Ordering::Release);
}

/// Install the wall clock used for certificate validity checks.  A zero value
/// means "unset", and handshakes fail closed with E_TIME.
pub fn set_time(unix_seconds: u64) {
    WALL_SECONDS.store(unix_seconds, Ordering::Release);
}

/// getrandom 0.4 custom backend entry point (see `.cargo/config.toml`).
#[no_mangle]
pub unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    if dest.is_null() || len == 0 {
        return Err(getrandom::Error::UNEXPECTED);
    }
    let p = RNG_HOOK.load(Ordering::Acquire);
    if p == 0 {
        return Err(getrandom::Error::new_custom(1));
    }
    // SAFETY: only `fn(&mut [u8]) -> bool` is ever stored in RNG_HOOK.
    let f: RngFn = unsafe { core::mem::transmute(p) };
    let buf = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    if f(buf) {
        Ok(())
    } else {
        Err(getrandom::Error::new_custom(2))
    }
}

#[derive(Debug)]
struct Clock;

impl rustls::time_provider::TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        let s = WALL_SECONDS.load(Ordering::Acquire);
        if s == 0 {
            None
        } else {
            Some(UnixTime::since_unix_epoch(Duration::from_secs(s)))
        }
    }
}

fn config() -> Result<&'static ClientConfig, TlsError> {
    let p = CONFIG.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: only leaked Arcs are stored here.
        return Ok(unsafe { &*p });
    }
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // SAFETY: see ExtraRoots; config building happens once.
    for der in unsafe { (*EXTRA_ROOTS.0.get()).iter() } {
        let _ = roots.add(CertificateDer::from(der.clone()));
    }
    let provider = rustls_rustcrypto::provider();
    let mut cfg = ClientConfig::builder_with_details(Arc::new(provider), Arc::new(Clock))
        .with_safe_default_protocol_versions()
        .map_err(|e| TlsError::new(E_CONFIG, alloc::format!("TLS config: {e}").as_bytes()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Offer HTTP/2 first and HTTP/1.1 as the fallback.  The server's
    // selection is exposed by `TlsConn::alpn_protocol`; the transport is
    // chosen after the handshake and never changed afterwards.  ALPN is not
    // a downgrade mechanism: a verified `h2` handshake stays h2.
    cfg.alpn_protocols = alloc::vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    cfg.enable_early_data = false;
    let leaked: &'static ClientConfig = {
        let boxed = Arc::new(cfg);
        let ptr = Arc::into_raw(boxed) as *mut ClientConfig;
        // SAFETY: the pointer is a leaked Arc and never freed.
        unsafe { &*ptr }
    };
    CONFIG.store(leaked as *const ClientConfig as *mut ClientConfig, Ordering::Release);
    Ok(leaked)
}

fn arc_config(cfg: &'static ClientConfig) -> Arc<ClientConfig> {
    let ptr = cfg as *const ClientConfig as *mut ClientConfig;
    // SAFETY: increment the leaked Arc's refcount (never dropped to zero).
    unsafe {
        Arc::increment_strong_count(ptr);
        Arc::from_raw(ptr)
    }
}

fn tls_error(e: rustls::Error) -> TlsError {
    let kind = match e {
        rustls::Error::InvalidCertificate(_) => E_CERT,
        rustls::Error::NoCertificatesPresented => E_CERT,
        rustls::Error::FailedToGetCurrentTime => E_TIME,
        rustls::Error::FailedToGetRandomBytes => E_RANDOM,
        rustls::Error::AlertReceived(_) => E_PROTOCOL,
        rustls::Error::PeerIncompatible(_) => E_PROTOCOL,
        rustls::Error::PeerMisbehaved(_) => E_PROTOCOL,
        rustls::Error::InvalidMessage(_) => E_PROTOCOL,
        rustls::Error::InappropriateMessage { .. } => E_PROTOCOL,
        rustls::Error::InappropriateHandshakeMessage { .. } => E_PROTOCOL,
        rustls::Error::NoApplicationProtocol => E_PROTOCOL,
        rustls::Error::DecryptError => E_PROTOCOL,
        rustls::Error::PeerSentOversizedRecord => E_PROTOCOL,
        rustls::Error::HandshakeNotComplete => E_PROTOCOL,
        _ => E_PROTOCOL,
    };
    TlsError::new(kind, alloc::format!("{e}").as_bytes())
}

pub struct TlsConn {
    conn: UnbufferedClientConnection,
    fd: usize,
    send: SendFn,
    recv: RecvFn,
    inbuf: Vec<u8>,
    outbuf: Vec<u8>,
    plain: Vec<u8>,
    plain_pos: usize,
    eof: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    Again,
    Recv,
    Flush,
    Eof,
    Done,
}

impl TlsConn {
    /// Start a TLS client handshake on an already-connected TCP socket.
    ///
    /// `host` is the URL host; DNS names are sent as SNI and verified against
    /// the certificate.  Certificate, hostname and validity checks are always
    /// performed by webpki; there is no insecure mode.
    pub fn connect(
        fd: usize,
        host: &[u8],
        send: SendFn,
        recv: RecvFn,
    ) -> Result<TlsConn, TlsError> {
        let cfg = config()?;
        let name = core::str::from_utf8(host)
            .map_err(|_| TlsError::new(E_CONFIG, b"invalid host name"))?;
        let name = ServerName::try_from(name.to_owned())
            .map_err(|_| TlsError::new(E_CONFIG, b"invalid TLS server name"))?;
        let conn = UnbufferedClientConnection::new(arc_config(cfg), name)
            .map_err(tls_error)?;
        let mut t = TlsConn {
            conn,
            fd,
            send,
            recv,
            inbuf: Vec::with_capacity(4096),
            outbuf: Vec::with_capacity(4096),
            plain: Vec::with_capacity(4096),
            plain_pos: 0,
            eof: false,
        };
        // Drive the handshake to completion before returning.
        loop {
            if !t.conn.is_handshaking() && t.outbuf.is_empty() {
                return Ok(t);
            }
            let (act, _n) = t.step(None)?;
            // TLS 1.2 can finish the handshake while the last state is
            // WriteTraffic with no buffered input; do not block waiting for
            // application data before returning a usable connection.
            if !t.conn.is_handshaking() && t.outbuf.is_empty() {
                return Ok(t);
            }
            match act {
                Act::Flush => t.flush_out()?,
                Act::Recv => {
                    if !t.recv_more()? {
                        return Err(TlsError::new(E_IO, b"server closed during TLS handshake"));
                    }
                }
                Act::Eof => {
                    return Err(TlsError::new(E_IO, b"server closed during TLS handshake"));
                }
                Act::Again => {}
                Act::Done => return Ok(t),
            }
        }
    }

    pub fn is_handshaking(&self) -> bool {
        self.conn.is_handshaking()
    }

    /// 12 or 13 after the handshake, 0 while it is still running.
    pub fn protocol_version(&self) -> u8 {
        match self.conn.protocol_version() {
            Some(rustls::ProtocolVersion::TLSv1_3) => 13,
            Some(rustls::ProtocolVersion::TLSv1_2) => 12,
            _ => 0,
        }
    }

    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    fn send_raw(&mut self, data: &[u8]) -> Result<(), TlsError> {
        let mut off = 0usize;
        let mut retries = 0;
        while off < data.len() {
            let n = (self.send)(self.fd, data[off..].as_ptr(), data.len() - off);
            if n > 0 {
                off += n as usize;
                retries = 0;
            } else if n == 0 || retries < 4 {
                retries += 1;
            } else {
                return Err(TlsError::new(E_IO, b"TCP send failed"));
            }
        }
        Ok(())
    }

    fn flush_out(&mut self) -> Result<(), TlsError> {
        if self.outbuf.is_empty() {
            return Ok(());
        }
        let out = core::mem::take(&mut self.outbuf);
        let r = self.send_raw(&out);
        self.outbuf = out;
        self.outbuf.clear();
        r
    }

    fn recv_more(&mut self) -> Result<bool, TlsError> {
        if self.inbuf.len() >= IN_CAP {
            return Err(TlsError::new(E_PROTOCOL, b"TLS input buffer exhausted"));
        }
        let room = (IN_CAP - self.inbuf.len()).min(8192);
        let old = self.inbuf.len();
        self.inbuf.resize(old + room, 0);
        let n = (self.recv)(self.fd, self.inbuf[old..].as_mut_ptr(), room);
        if n > 0 {
            self.inbuf.truncate(old + n as usize);
            Ok(true)
        } else {
            self.inbuf.truncate(old);
            if n == 0 {
                self.eof = true;
                Ok(false)
            } else {
                Err(TlsError::new(E_IO, b"TCP receive failed"))
            }
        }
    }

    /// Process one rustls state.  `app` is Some for `write_all`.
    fn step(&mut self, app: Option<&[u8]>) -> Result<(Act, usize), TlsError> {
        let mut outbuf = core::mem::take(&mut self.outbuf);
        let mut plain = core::mem::take(&mut self.plain);
        let mut written = 0usize;
        let mut discard = 0usize;
        let mut act = Act::Again;
        {
            let UnbufferedStatus { discard: d, state } =
                self.conn.process_tls_records(&mut self.inbuf[..]);
            discard = d;
            match state.map_err(tls_error)? {
                ConnectionState::ReadTraffic(mut traffic) => {
                    let before = plain.len();
                    let mut got = false;
                    while let Some(record) = traffic.next_record() {
                        let AppDataRecord {
                            discard: extra,
                            payload,
                        } = record.map_err(tls_error)?;
                        discard += extra;
                        if !payload.is_empty() {
                            got = true;
                        }
                        if plain.len() + payload.len() <= PLAIN_CAP {
                            plain.extend_from_slice(payload);
                        }
                    }
                    // If this state produced no application bytes and the
                    // input buffer is drained, ask for more records.  The
                    // previous unconditional `Again` spun 4096 times and
                    // failed with "state machine did not converge" whenever
                    // a large body needed a second read after the first
                    // plaintext buffer was consumed.
                    act = if (got && plain.len() > before) || discard > 0 {
                        Act::Again
                    } else {
                        Act::Recv
                    };
                }
                ConnectionState::EncodeTlsData(mut enc) => {
                    // rustls may emit several handshake chunks before asking
                    // for a TransmitTlsData state; append rather than
                    // overwriting earlier chunks.
                    let start = outbuf.len();
                    outbuf.resize(start + 2048, 0);
                    let mut need = 0usize;
                    match enc.encode(&mut outbuf[start..]) {
                        Ok(n) => {
                            outbuf.truncate(start + n);
                        }
                        Err(EncodeError::InsufficientSize(e)) => {
                            need = e.required_size;
                        }
                        Err(_) => return Err(TlsError::new(E_PROTOCOL, b"TLS encode error")),
                    }
                    if need > 0 {
                        outbuf.resize(start + need, 0);
                        let n = enc
                            .encode(&mut outbuf[start..])
                            .map_err(|_| TlsError::new(E_PROTOCOL, b"TLS encode error"))?;
                        outbuf.truncate(start + n);
                    }
                    act = Act::Again;
                }
                ConnectionState::TransmitTlsData(transmit) => {
                    transmit.done();
                    act = Act::Flush;
                }
                ConnectionState::BlockedHandshake => {
                    act = Act::Recv;
                }
                ConnectionState::WriteTraffic(mut wt) => {
                    if let Some(data) = app {
                        if !data.is_empty() {
                            if outbuf.len() < OUT_CAP {
                                outbuf.resize(OUT_CAP, 0);
                            }
                            let chunk = &data[..data.len().min(16 * 1024)];
                            let n = wt
                                .encrypt(chunk, &mut outbuf[..])
                                .map_err(|_| TlsError::new(E_PROTOCOL, b"TLS encrypt error"))?;
                            outbuf.truncate(n);
                            written = chunk.len();
                            act = Act::Flush;
                        } else {
                            act = Act::Done;
                        }
                    } else if discard > 0 {
                        act = Act::Again;
                    } else {
                        act = Act::Recv;
                    }
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    self.eof = true;
                    act = Act::Eof;
                }
                ConnectionState::ReadEarlyData(_) => {
                    return Err(TlsError::new(E_PROTOCOL, b"unexpected TLS early data"));
                }
                _ => {
                    return Err(TlsError::new(E_PROTOCOL, b"unknown TLS state"));
                }
            }
        }
        self.outbuf = outbuf;
        self.plain = plain;
        if discard > 0 {
            if discard > self.inbuf.len() {
                return Err(TlsError::new(E_PROTOCOL, b"TLS discard overrun"));
            }
            self.inbuf.drain(..discard);
        }
        Ok((act, written))
    }

    /// Pump rustls until decrypted application data is available or EOF.
    fn pump(&mut self) -> Result<(), TlsError> {
        let mut steps = 0usize;
        while self.plain_pos >= self.plain.len() {
            if self.eof {
                return Ok(());
            }
            steps += 1;
            if steps > MAX_STEPS {
                return Err(TlsError::new(E_PROTOCOL, b"TLS state machine did not converge"));
            }
            let (act, _) = self.step(None)?;
            match act {
                Act::Flush => self.flush_out()?,
                Act::Recv => {
                    if !self.recv_more()? {
                        return Ok(());
                    }
                }
                Act::Eof => return Ok(()),
                Act::Done => return Ok(()),
                Act::Again => {}
            }
        }
        Ok(())
    }

    /// Read decrypted bytes.  Returns 0 at TLS EOF.
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, TlsError> {
        if self.plain_pos >= self.plain.len() {
            self.plain.clear();
            self.plain_pos = 0;
            self.pump()?;
        }
        if self.plain_pos >= self.plain.len() {
            return Ok(0);
        }
        let n = (self.plain.len() - self.plain_pos).min(out.len());
        out[..n].copy_from_slice(&self.plain[self.plain_pos..self.plain_pos + n]);
        self.plain_pos += n;
        if self.plain_pos >= self.plain.len() {
            self.plain.clear();
            self.plain_pos = 0;
        }
        Ok(n)
    }

    /// Encrypt and send all of `data` as TLS application data.
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), TlsError> {
        let mut off = 0usize;
        let mut steps = 0usize;
        while off < data.len() {
            steps += 1;
            if steps > MAX_STEPS {
                return Err(TlsError::new(E_PROTOCOL, b"TLS write did not converge"));
            }
            let (act, n) = self.step(Some(&data[off..]))?;
            off += n;
            match act {
                Act::Flush => self.flush_out()?,
                Act::Recv => {
                    if !self.recv_more()? {
                        return Err(TlsError::new(E_IO, b"server closed during TLS write"));
                    }
                }
                Act::Eof => return Err(TlsError::new(E_IO, b"TLS connection closed during write")),
                Act::Done => {}
                Act::Again => {}
            }
        }
        Ok(())
    }

    /// Send a TLS close_notify and flush it.  The TCP fd is closed by the
    /// caller afterwards.  A clean alert matters on the QEMU guestfwd bench:
    /// it lets the host TLS server and the forwarding process release the
    /// connection before the next request.
    pub fn close(&mut self) {
        if self.conn.is_handshaking() {
            let _ = self.flush_out();
            return;
        }
        for _ in 0..8 {
            let mut outbuf = core::mem::take(&mut self.outbuf);
            let mut discard = 0usize;
            let mut sent = false;
            let mut finished = false;
            {
                let status = self.conn.process_tls_records(&mut self.inbuf[..]);
                discard = status.discard;
                match status.state {
                    Ok(ConnectionState::WriteTraffic(mut wt)) => {
                        if outbuf.len() < OUT_CAP {
                            outbuf.resize(OUT_CAP, 0);
                        }
                        if let Ok(n) = wt.queue_close_notify(&mut outbuf[..]) {
                            outbuf.truncate(n);
                            sent = true;
                        }
                    }
                    Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                        let start = outbuf.len();
                        outbuf.resize(start + 2048, 0);
                        let mut need = 0usize;
                        match enc.encode(&mut outbuf[start..]) {
                            Ok(n) => outbuf.truncate(start + n),
                            Err(EncodeError::InsufficientSize(e)) => need = e.required_size,
                            Err(_) => finished = true,
                        }
                        if need > 0 {
                            outbuf.resize(start + need, 0);
                            if let Ok(n) = enc.encode(&mut outbuf[start..]) {
                                outbuf.truncate(start + n);
                            } else {
                                finished = true;
                            }
                        }
                    }
                    Ok(ConnectionState::TransmitTlsData(t)) => {
                        t.done();
                    }
                    Ok(ConnectionState::PeerClosed) | Ok(ConnectionState::Closed) => {
                        finished = true;
                    }
                    _ => {}
                }
            }
            self.outbuf = outbuf;
            if discard > 0 && discard <= self.inbuf.len() {
                self.inbuf.drain(..discard);
            }
            if sent {
                let _ = self.flush_out();
                return;
            }
            if finished {
                let _ = self.flush_out();
                return;
            }
        }
        let _ = self.flush_out();
    }
}

/// Add a DER-encoded trust anchor for this process.  This is for private
/// CAs (e.g. a test or enterprise root); it is not a verification bypass and
/// is only effective before the first TLS connection builds the config.
pub fn add_root_der(der: &[u8]) -> bool {
    // The config is immutable once built; callers must load roots first.
    if !CONFIG.load(Ordering::Acquire).is_null() {
        return false;
    }
    // SAFETY: single-threaded, before config() is first called.
    unsafe { (*EXTRA_ROOTS.0.get()).push(der.to_vec()) };
    true
}
