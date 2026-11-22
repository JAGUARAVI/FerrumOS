# HTTPS in the FerrumOS browser

The in-tree browser now speaks `https://` with a **vendored, vetted Rust TLS
stack** — not a hand-written record layer and not a certificate-checking
shortcut.  This document states exactly what is implemented, what is tested,
and what is still missing.

![Browser over verified HTTPS](screenshot-browser-tls.png)

*The native in-tree browser after a trusted HTTPS page through the vendored
no_std rustls stack; `make test-browser-tls` also captures wrong-hostname,
untrusted, expired and downgrade-refusal pages.*

## Stack

`third_party/tls/` is a `no_std` Cargo workspace with two crates:

| crate | role |
|---|---|
| `ferrum-tls` | rustls 0.23.46 client transport over the FerrumOS socket ABI, pure-Rust RustCrypto provider, webpki-roots, SNI/hostname/validity verification, ALPN `http/1.1` |
| `ferrum-heap` | 16 MiB `brk`-backed global allocator (`linked_list_allocator`) used by rustls and the browser |

Dependencies are pinned by `third_party/tls/Cargo.lock` and vendored under
`third_party/tls/vendor/`; `.cargo/config.toml` forces offline builds.  There
is **no C, assembly-backed or aws-lc/ring provider**:

* `rustls` 0.23.46 with `default-features = false, features = ["tls12"]`
  (TLS 1.2 and TLS 1.3; no logging, no std).
* `rustls-rustcrypto` 0.1.0-pre.0 with the RustCrypto `aead`, `aes-gcm`,
  `chacha20poly1305`, `p256`, `p384`, `rsa`, `ed25519-dalek`, `sha2`, `hmac`
  and `x25519-dalek` implementations.  It is a **pre-release** provider; its
  upstream README explicitly warns that it is not FIPS-certified and not
  production-audited.
* `webpki-roots` 1.0.12 (Mozilla/CCADB WebPKI roots).
* `getrandom` 0.4 is compiled with its **custom backend**; the only entropy
  source is `ferrum-tls::__getrandom_v03_custom`, which the browser wires to
  the kernel CSPRNG (`SYS_RANDOM`).
* Certificate validity uses the kernel wall clock (`SYS_TIME`, parsed to Unix
  seconds).  If the clock is unavailable the handshake fails closed
  (`FailedToGetCurrentTime`); it never skips the expiry check.

rustls' **unbuffered API** is used (`UnbufferedClientConnection` /
`process_tls_records`).  This avoids a `std` shim entirely: the transport
crate is `#![no_std] + alloc`, and the final browser supplies only a global
allocator, entropy and time.

### Build

```sh
export PATH=$HOME/.cargo/bin:$PATH
third_party/tls/build.sh          # or: make, which runs it before userland
./user/build.sh                   # browser links build/tls/*
```

`user/build.sh` passes `--cfg ferrum_https` only for the browser.  The
Boa-based `/bin/js` runtime includes the same HTTP client but no TLS symbols;
its `fetch` remains plain HTTP.  `make` runs the TLS rlib build before the
userland stamp.

### Trust anchors

Verification is always on.  The browser trusts:

1. the `webpki-roots` bundle, and
2. optional DER trust anchors supplied with `--ca <path>` (for a private CA
   or the test CA).

`--ca` adds a root; it does not disable chain building, hostname matching or
expiry.  There is no `dangerous()` verifier and no way to accept an arbitrary
certificate from the UI.  The test CA is injected into a throw-away image at
`/disk/test-ca.der`.

## Browser behaviour

* `https://` GET is supported with the same bounded response buffer as HTTP
  (1 MiB body).  The TLS record transport runs over the existing native TCP
  socket path (`SYS_SOCKET`/`SYS_CONNECT`/`SYS_SEND`/`SYS_RECV`).
* Requests send SNI for DNS names, `Host` (with non-default port), ALPN
  `http/1.1`, `Connection: close` and `Accept-Encoding: identity`.
* Redirects are followed up to five times; relative references inherit the
  base scheme, so an https page stays https.  `http -> https` is allowed;
  `https -> http` is refused with `E_DOWNGRADE` and the plaintext target is
  never contacted.
* `Content-Length` and chunked transfer (extensions and trailers) are parsed
  over TLS.  Bodies larger than 1 MiB are truncated with the existing
  indicator.
* Images referenced from an https page (or an absolute https URL) use the
  same transport.
* TLS failures render a dedicated "TLS connection failed" page with the
  rustls reason.  There is **no plaintext fallback** on any error path.
* The mode chip reads HTTPS and the serial log carries `secure=1` and
  `tlsver=12|13` on success, and `status=tls tlsmsg=...` on failure.

## Tests

`make test-browser-tls` runs `tests/browser/tls_test.py` (BIOS, q35, e1000,
TCG).  It does not touch the public Internet.  The HTTPS/HTTP fixtures run
**inside FerrumOS** as static Linux-ABI tasks (`third_party/tls/tls-server`,
injected into the test image) and listen on guest loopback.  QEMU 8.2's
user-net `guestfwd` is reliable only for the first connection on a rule, which
cannot exercise redirects or a second page; in-guest loopback gives the
browser a normal multi-connection server without weakening any TLS check.  The
native browser, kernel socket path, rustls client, trust store and verifier
remain the code under test.  (QEMU is still the machine; the test server is a
fixture, not part of the shipped system.)  The kernel socket table was raised
from 16 to 64 slots so the fixture listeners plus normal browser connections do
not exhaust it; that is a capacity change, not a verification change.

The harness generates a test CA, a trusted RSA leaf with an IP SAN, a
TLS-1.2-only leaf, a wrong-name leaf, an untrusted-CA leaf and an expired
leaf, then proves:

1. trusted certificate + IP SAN + TLS 1.3 renders, `tlsver=13`, `secure=1`;
2. TLS 1.2 negotiates when the server caps the version;
3. Content-Length and chunked bodies are decoded over TLS;
4. an HTTPS redirect to a second HTTPS port is followed;
5. an http:// page upgrades through a redirect to HTTPS;
6. a wrong host name is rejected (rustls `NotValidForName`);
7. an untrusted CA is rejected (`UnknownIssuer`);
8. an expired certificate is rejected (`Expired`);
9. a plaintext server on an https port produces a clean TLS protocol error;
10. an https->http redirect is refused and its plaintext target is never
    contacted (the fixture prints `PLAIN-HIT /leak` if it is);
11. a valid https page still works after every failure (no panic or dead
    state), and Ctrl+Q exits 0.

The harness also runs a host-only `sni_probe` binary built from the same
`ferrum-tls` crate.  It connects to a Python TLS server for `sni.test`, whose
certificate carries `DNS:sni.test`; the server rejects the handshake unless it
observes `SNI=sni.test`.  This proves that a DNS-name SNI is sent and verified.
The kernel end-to-end cases use an IP SAN because the in-guest fixture is
addressed as `127.0.0.1`.

The browser also emits a short `[btls]` status line three times before the
long `[browser]` line.  The 16550 serial mirror can drop bytes under TCG load;
the test asserts on at least one intact copy, while screenshots and the full
transcript remain available as diagnostics.

Evidence: `build/browser-tls-test.log` (full serial transcript),
`build/browser-tls-ok.png`, `build/browser-tls-bad-name.png`,
`build/browser-tls-downgrade.png`, `build/browser-tls-shell.png`.

`make test-browser` keeps the existing HTTP/file/GUI coverage.  Its old
"TLS unsupported" step now points `https://` at a reserved `.invalid` name and
asserts a clean network failure (no panic, no fallback); the certificate
matrix lives in `make test-browser-tls`.

### What is *not* proven

* This is **not an independent security audit**.  It proves integration and
  a set of negative cases against rustls/webpki; it does not prove the
  cryptographic implementations free of side channels or memory-safety bugs.
* rustls-rustcrypto is `0.1.0-pre.0`; upstream calls it unsuitable for
  production and not FIPS-certified.  This is a deliberate integration
  trade-off to avoid C/asm providers in the freestanding build.
* No OCSP, CRL, certificate transparency or revocation checking.  webpki
  performs chain, name, signature and validity checks only.
* No client certificates, no session resumption/tickets, no ECH, no
  certificate pinning, no HSTS, no proxy, no HTTP authentication.
* Chunked parsing is bounded and tested but not fuzzed; no gzip/deflate
  content decoding is implemented.
* TLS handshakes are synchronous and block the browser's UI loop; there is
  no async runtime.
* The browser limits a response to 1 MiB and has 16 MiB of TLS heap; huge
  pages/certificate chains outside those bounds fail or truncate.

## HTTP/2 and HTTP/3 assessment

**HTTP/2:** not landed.  rustls can offer `h2` via ALPN, but the browser has
no HPACK decoder, no stream multiplexer, no flow-control scheduler and no
HTTP/2 framing.  Adding `h2`/`httlib-hpack` would require an async or
state-machine HTTP layer and a new test fixture; advertising `h2` without
those would break pages.  The browser therefore offers only `http/1.1`, and a
server that selects only h2 produces a clean TLS/handshake failure rather
than an incorrect page.

**HTTP/3:** not landed and not feasible in this milestone.  It requires QUIC
(UDP), TLS 1.3-over-QUIC record mapping, QPACK, connection IDs, loss
recovery and usually an async runtime.  FerrumOS' network stack is a polled
IPv4 TCP/UDP stack with no QUIC implementation, the browser has no UDP TLS
transport, and there is no async executor.  The honest blocker list is: no
QUIC crate/implementation in-tree, no UDP-connected TLS API in the kernel,
no async runtime, no QPACK/HPACK, and no HTTP/3 test server path through
slirp `guestfwd` (TCP-only).
