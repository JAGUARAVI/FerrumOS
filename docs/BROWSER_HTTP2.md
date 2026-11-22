# HTTP/2 in the FerrumOS browser

The in-tree ring-3 browser (`user/browser/`) speaks HTTP/2 over the rustls
TLS transport in `third_party/tls` when the server selects ALPN `h2`.  It is
a real, bounded client implementation of HTTP/2 framing and HPACK, not a
translation layer over HTTP/1.1 and not a claim of Firefox/Gecko parity.

## Architecture

```
https:// URL
  net::parse_http_url / resolve_host / TCP connect
  rustls handshake  (SNI, chain, hostname, validity, ALPN offered: h2, http/1.1)
      |
      +-- ALPN h2        -> user/browser/http2.rs  (stream 1)
      +-- ALPN http/1.1  -> existing HTTP/1.1 request/response path
      +-- no ALPN        -> HTTP/1.1 (legacy server behaviour)
      +-- other ALPN     -> protocol error; never guessed or downgraded
      |
  response body -> HTML/CSS parser -> layout -> paint
```

`user/browser/http2.rs` owns the connection after the TLS handshake:

* client connection preface, one SETTINGS frame (ENABLE_PUSH=0,
  MAX_HEADER_LIST_SIZE=64 KiB, INITIAL_WINDOW_SIZE=1 MiB) and a connection
  WINDOW_UPDATE to 1 MiB;
* one GET request on stream 1, encoded with HPACK static-table names and raw
  literal values (no dynamic indexing, no Huffman encoding);
* SETTINGS/SETTINGS ACK, HEADERS + CONTINUATION, DATA, WINDOW_UPDATE, PING
  (ACK), RST_STREAM and GOAWAY;
* strict stream-id, frame-length and continuation-interleaving checks;
* HPACK static table (61 entries), a dynamic table with eviction and
  SETTINGS_HEADER_TABLE_SIZE enforcement, integer and string decoding with
  RFC 7541 Appendix B Huffman decoding;
* response header extraction for `:status`, `content-type`, `location` and
  `content-length`, then body accumulation and END_STREAM.

The HTTP client in `net.rs` keeps redirect policy, URL resolution and the
HTTPS-to-HTTP downgrade refusal.  HTTP/2 redirects (`3xx` + `location`) are
followed with the same five-hop limit as HTTP/1.1.  `HttpOutcome` exposes the
application protocol (`PROTO_H1` / `PROTO_H2`); the browser status bar and
the serial logs print `(h2)` / `proto=h2`.

## Bounds and validation

| Resource | Limit |
|---|---|
| frame payload | 16 KiB (advertised `SETTINGS_MAX_FRAME_SIZE` default; larger peer frames are a connection error) |
| header block (HEADERS + CONTINUATION) | 64 KiB |
| decoded header list | 64 KiB of `name + value + 32`, at most 256 fields |
| HPACK dynamic table | 4 KiB, with eviction; a size update above the limit is an error |
| HPACK integer | 24 bits of value and 4 continuation bytes |
| HPACK string | 64 KiB value / 8 KiB name |
| response body | 1 MiB (`MAX_BODY`); exceeding it sends RST_STREAM(CANCEL) and reports the limit |
| frame count | 200,000 per response |
| receive timeouts | 8 consecutive socket timeouts before failing |

Rejected without panicking: index 0, dynamic indices past the table,
truncated or overflowing integers, Huffman EOS, Huffman padding longer than
7 bits or not all ones, truncated strings, uppercase/NUL/CR/LF header names,
CR/LF/NUL header values, pseudo-headers after regular headers, duplicate or
invalid `:status`, connection-specific headers (`connection`,
`transfer-encoding`, `upgrade`, ...), DATA before HEADERS or after
END_STREAM, HEADERS/CONTINUATION on the wrong stream, frames interleaved in a
CONTINUATION sequence, PUSH_PROMISE after push was disabled, malformed
SETTINGS/PING/GOAWAY/RST_STREAM/WINDOW_UPDATE, `content-length` mismatch and
a `204`/`304` with a body.  Trailers (a second HEADERS block) are explicitly
unsupported and rejected.

## ALPN and fallback rules

* The rustls config advertises `["h2", "http/1.1"]`.  Certificate
  verification is unchanged; ALPN never weakens it and there is no insecure
  mode.
* A verified handshake that selects `h2` stays HTTP/2.  A framing, HPACK or
  stream error is shown as an HTTP/2 protocol error; the browser does not
  retry HTTP/1.1 on that connection.
* A server selecting `http/1.1` gets the existing HTTP/1.1 client.
* A server selecting no ALPN gets HTTP/1.1 (the pre-ALPN HTTPS convention).
* Any other ALPN result is a hard protocol error.
* `http://` URLs stay HTTP/1.1; h2c (cleartext upgrade) is not implemented.

## Tests and evidence

```sh
make test-browser-http2   # host HPACK unit vectors + QEMU HTTP/2 matrix
```

The target first builds `tests/browser/http2/unit_runner.rs` with
`rustc --test`; it compiles the production `user/browser/http2.rs` against a
small stub and checks RFC 7541 integer/Huffman vectors, dynamic-table
behaviour, index-zero rejection and header-list bounds.

`tests/browser/http2/host_h2_test.py` then compiles the same production
`http2.rs` with a plain TCP transport and drives it against
`tests/browser/http2/h2_server.py` (a dependency-free Python fixture), so
framing/HPACK bugs fail quickly without QEMU.

`tests/browser/http2/host_tls_test.py` links the same production `http2.rs`
with the production `third_party/tls` ferrum-tls transport and drives it
against that Python origin over TLS with ALPN h2.  This is the large-transfer
and Huffman gate: 20 KiB header blocks, a >300 KiB DATA body, redirects,
204/END_STREAM and malformed frames all execute through the real rustls
client code.  Host sockets replace only the kernel `SYS_SOCKET` calls.

Finally `tests/browser/http2/http2_test.py` boots `build/ferrum-bios.img`
(BIOS, TCG) and starts static Linux-ABI origins inside FerrumOS on guest
loopback (`tests/browser/http2/server`, a fixture with rustls and a minimal
HTTP/2 server).  This follows `test-browser-tls`: guest loopback makes
multiple sequential TLS connections deterministic, whereas QEMU user-net
host-loopback can drop SYNs under TCG.  The origins are fixtures only: no
Firefox, no Python `h2`/`hpack` dependency, and no product server.

### QEMU large-transfer limitation

The in-guest HTTPS origin currently stalls when a single guest-loopback TCP
flow exceeds roughly 7 KiB: the browser receives the first 6-7 KiB
(one HEADERS/DATA frame group), then `SYS_RECV` blocks for its 60 s timeout
and returns EAGAIN.  Small pages, redirects and malformed cases are
unaffected.  The host plain and host TLS harnesses transfer 20 KiB headers
and 300 KiB bodies through the same HTTP/2/TLS code successfully, which
isolates the stall to the kernel loopback flow-control path rather than
HPACK, framing, rustls or the browser.  Large transfers are therefore
asserted by the host TLS gate; the QEMU matrix covers ALPN/fallback,
certificate failures, UI rendering, sequential requests and protocol-error
pages.  A kernel/net loopback window fix is the next step to move the large
cases into QEMU; kernel/net is outside this transport change.

Checks (the scripts print `PASS`/`FAIL` per line):

* host unit: RFC 7541 integer/Huffman vectors, dynamic table, index-0 and
  header-list bounds (7 tests);
* host plain integration: `H2-OK`, 20 KiB HEADERS + CONTINUATION, >300 KiB
  DATA body, Huffman redirect, plain redirect, 204, and six malformed
  cases rejected;
* host TLS integration: the same matrix through real rustls (TLS 1.3,
  ALPN h2), including the 20 KiB header block and 300 KiB body;
* QEMU: ALPN h2, TLS 1.3, `status=200`, `proto=h2`, title `H2-OK`, green
  paint;
* QEMU: a Huffman-encoded `location` redirect (`H2-HUFF`), proving Huffman
  decode, and a plain HTTP/2 302 redirect (`H2-FINAL`);
* QEMU: at least six sequential h2 requests/sessions seen by the fixture;
* QEMU: malformed HEADERS on stream 0, HPACK index 0, a frame interleaved
  with CONTINUATION, RST_STREAM and pre-response GOAWAY all render a clear
  `HTTP/2 protocol error` page;
* raw HTTP/1.1 after an h2 ALPN selection is rejected, not downgraded;
* ALPN `http/1.1` and no-ALPN servers both render over `proto=http/1.1`;
* a wrong-hostname certificate and an untrusted CA are rejected before any
  HTTP/2 frame is processed;
* a valid h2 page still loads after every failure, then Ctrl+Q exits 0.

Evidence is written to:

* `build/browser-http2-test.log` (checks plus full serial transcript);
* `build/browser-http2-ok.png`, `build/browser-http2-recovery.png`
  (screenshots);
* `build/hpack-unit` (host unit test binary).

`make test-browser-tls`, `make test-browser`, `make test`, and `make verify`
remain the surrounding regression gates.

## Explicit gaps (not implemented)

* HTTP/3, QUIC, QPACK.
* Multiplexing beyond one request per connection, stream priorities and
  dependency trees.  One request stream is opened; frames for other streams
  are rejected.  Flow control is implemented with 1 MiB windows and
  WINDOW_UPDATE, but no sophisticated scheduling.
* Server push (disabled; PUSH_PROMISE is an error), trailers, 100-continue.
* gzip/deflate/br content coding; cookies and authentication headers; HTTP/2
  proxy/CONNECT; connection reuse or pooling; DNS-over-HTTPS.
* Public-Internet CA testing.  The suite uses a local test CA loaded with
  `--ca`; the WebPKI root store is present but not exercised against live
  sites here.
* Independent security audit.  HPACK/HTTP/2 parsing is bounded and tested
  against the malformed cases above, but this is not an audit.
* Firefox/Gecko parity.  This is the in-tree browser's transport.

## Scope and native-ABI confirmation

This work is transport-only.  `/bin/browser` remains a freestanding native
FerrumOS program: `no_std` + `alloc`, static ET_EXEC, `int 0x80` syscalls and
the in-tree DOM/HTML/CSS/layout/JS engine.  No Blitz, wry, GTK, WebKit,
X11/Wayland client, Linux-ABI subprocess or Linux-side renderer is linked or
invoked by the browser.  The in-guest `tests/browser/http2/server` fixture is
Linux-ABI test scaffolding started only by `http2_test.py`; it is not part of
the image and never called by `/bin/browser`.

Transport files changed:

* `user/browser/http2.rs` (new): framing, HPACK, bounded stream engine.
* `user/browser/hpack_tables.rs` (new, generated): RFC 7541 Appendix B tree.
* `user/browser/net.rs`: ALPN result, HTTP/2 branch, protocol reporting.
* `third_party/tls/ferrum-tls/src/lib.rs`: offer `h2`+`http/1.1`; fix the
  unbuffered read state so a drained input buffer asks for more bytes instead
  of spinning or misreporting a large response.
* `user/programs/browser.rs`: module declarations only.

No `user/browser/dom*`, `html.rs`, `css.rs`, `layout.rs`, `js.rs`, `style.rs`
or `page.rs` file was modified.  `app.rs` has one small hook so the transport
result is visible and errors are clear:

* `Browser.proto` field + `Browser::new()` initialiser;
* `Browser::load()`: copy `HttpOutcome.proto`, append ` (h2)` to the HTTP
  status bar, and show a dedicated `HTTP/2 protocol error` page when
  `err == E_PROTOCOL` with a transport detail message;
* `Browser::log_compact()` and `Browser::log_load()`: add `proto=h2` /
  `proto=http/1.1` to the serial evidence.

An engine merge can reduce this to the two `proto` fields and the error-page
branch if the new engine exposes its own status/DOM API.

## Observed evidence

`make test-browser-http2` completed with:

```
RESULT: PASS (7 HTTP/2/HPACK unit tests)
RESULT: PASS (host HTTP/2 framing/HPACK integration)
RESULT: PASS (host TLS HTTP/2 full-stack)
RESULT: PASS
```

The QEMU `[browser]` lines include `secure=1 status=200 tlsver=13 proto=h2`
and `proto=http/1.1` for the ALPN/no-ALPN fallback origins; protocol failures
print `proto=h2` with a `title=HTTP/2 protocol error` page.

Evidence files:

* `build/browser-http2-test.log` — every QEMU check and the serial transcript
  (`H2-REQUEST`, `H2-SERVER-READY`, `[btls]`, `[browser]`);
* `build/browser-http2-ok.png`, `build/browser-http2-recovery.png`;
* `build/browser-tls-test.log` — the unchanged HTTPS/certificate suite;
* `build/browser-test.log` — the unchanged browser/HTTP suite;
* `build/test-bios.log`, `build/test-uefi.log` — core suite (23/23 each in
  this worktree);
* `build/hpack-unit` — the compiled RFC 7541 unit-test binary.

Surrounding gates in this run: `make test-browser-tls` PASS,
`make test-browser` PASS, `make test` PASS, `make verify` 21/21 on both
images.
