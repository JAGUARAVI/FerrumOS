# Vendored rustls stack

This directory builds the `no_std` TLS transport used by the FerrumOS browser.
It is deliberately separate from the Boa vendor tree because rustls'
**unbuffered** API needs no `std` shim at all.

```
third_party/tls/
  Cargo.toml                 workspace (ferrum-tls + ferrum-heap)
  Cargo.lock                 exact versions, including all vendored crates
  .cargo/config.toml         offline vendor source + getrandom custom backend
  ferrum-tls/                transport, SNI, verification, error mapping
  ferrum-heap/               brk-backed #[global_allocator]
  tls-server/                static Linux-ABI HTTPS/HTTP test fixture
                             (built only by tests/browser/tls_test.py; not
                             linked into the browser or shipped in images)
  vendor/                    crates.io source for Cargo.lock (no network build)
  build.sh                   cargo build + stage rlibs into build/tls
```

`tls-server` uses rustls with the ring provider and glibc, statically linked
at `0x400000`, because it runs as a Linux-ABI task inside the test VM.  It is
a fixture for the multi-connection HTTPS tests on guest loopback; the shipped
browser uses only `ferrum-tls`/`ferrum-heap` and the RustCrypto provider.

## Versions and features

* rustls 0.23.46, `default-features = false, features = ["tls12"]`
  (TLS 1.2 + 1.3, no logging, no std, no ring/aws-lc).
* rustls-rustcrypto 0.1.0-pre.0, `alloc`, `tls12`, `zeroize`.  This is the
  pure-Rust RustCrypto provider; upstream marks it pre-release and not
  production-audited.  The FerrumOS integration only uses its public
  `provider()` surface.
* webpki-roots 1.0.12 (WebPKI trust anchors).
* rustls-pki-types 1.16, getrandom 0.4 (custom backend), and their
  RustCrypto dependencies.  `linked_list_allocator` 0.10 supplies the heap.

`getrandom` is built with `--cfg getrandom_backend="custom"` (see
`.cargo/config.toml`), so it does not reference libc or the Linux getrandom
syscall.  `ferrum-tls` exports `__getrandom_v03_custom`, which forwards to a
function pointer installed by the browser; the browser points it at
`SYS_RANDOM`.  A missing hook returns a getrandom error and rustls fails the
handshake.

## Reproducing

```sh
export PATH=$HOME/.cargo/bin:$PATH
third_party/tls/build.sh
```

The build is `--locked --offline`; `vendor/` is the only crate source.  The
script stages every transitive rlib plus the final `libferrum_tls.rlib` and
`libferrum_heap.rlib` into `build/tls/`, and `user/build.sh` links them for
the browser only (`--cfg ferrum_https`).  The Boa `/bin/js` runtime does not
link TLS.

## Licensing

The vendored crates retain their own licenses (mostly MIT OR Apache-2.0).
`Cargo.lock` is the authoritative version list; see each `vendor/*/Cargo.toml`.
