# The in-tree browser: DOM, CSS, JavaScript, TLS and HTTP/2

`/bin/browser` is the shipping graphical browser in this tree.  It is a
freestanding Rust program on the native FerrumOS ABI, with its own
forgiving HTML parser, heap-backed DOM arena, CSS cascade and block/inline/
bounded-flex layout, a from-scratch page-script interpreter, a vendored rustls
TLS client, a bounded HTTP/2/HPACK client and a PNG subset decoder.  It draws
directly to the framebuffer and is driven by the kernel's keyboard and pointer
input path.

**The browser is not Firefox, Zen, Gecko, Servo, WebKit, Blink or
SpiderMonkey.**  It does not embed SpiderMonkey, V8, JavaScriptCore, Boa or
QuickJS, it does not load a shared renderer, it is not a Wayland or X11 client,
and it is not a Linux-ABI process.  The tested engine is a deliberate subset;
the boundaries are listed below and in `docs/COMPAT.md`.

## Binary and native-ABI proof

The browser is built by `user/build.sh` with `--cfg ferrum_https` and links the
vendored `ferrum-tls` and `ferrum-heap` rlibs.  It is a static `ET_EXEC` whose
entry is `USER_BASE + 4 MiB` (`0x10000400000`).  The build enforces a 6 MiB ELF
cap, above the historical 1 MiB userland cap because rustls and its pure-Rust
cryptography are part of the image.  At startup it installs the native `brk`
heap (16 MiB) used by the DOM, JavaScript values, image metadata and rustls, and
reserves a separate mmap window for framebuffer and image storage.  `--ca <path>`
adds one DER trust anchor before the event loop starts.

`make test-browser-native-abi` is a host-only guard over
`build/user/browser.elf` and `user/browser/*.rs`: `ET_EXEC` at `0x10000400000`,
no `PT_INTERP`, `PT_DYNAMIC`, `NEEDED` library or undefined symbols, size at
most 6 MiB, no `blitz`/`libgtk`/`libwayland`/`ld-linux`/`libc.so.6`/`libX11`/
`libwebkit` strings, and no `blitz`, `dlopen`, `spawn_linux`, `linux::spawn`,
`third_party/blitz`, `wry` or `webkit2` hook in `user/browser/*.rs`.  It is
static/source evidence, not a runtime syscall-dispatch proof.

Evidence: `user/programs/browser.rs`, `user/build.sh`, `tools/check_native_browser.py`,
`make test-browser-native-abi`.

## Page pipeline

```text
page bytes -> html.rs (tokenizer/tree builder) -> dom.rs (heap arena)
           -> css.rs (cascade) -> dom::flatten() -> layout.rs (Cmd list)
           -> gfx.rs (framebuffer)
      js.rs runs inline/external scripts, DOM bindings, events and timers
```

The initial cascade runs before scripts so `getComputedStyle()` has a resolved
style to read.  Inline `<script>` elements then execute in document order,
zero-delay timers are drained, and the final cascade, flatten and layout run.
DOM mutations from a script, listener or timer call `relayout()`, which repeats
cascade -> flatten -> layout -> repaint.  Timers are ticked from the browser's
input/repaint loop, which sleeps until the next clock second, caret blink or
JavaScript timer deadline instead of polling at a fixed rate.

`<script src>` is a synchronous fetch-and-inline step before the JS document
runs: `file://`, `http://` and `https://` sources are read or fetched, then the
element text replaces the external reference.  There is no `async`/`defer`
scheduler, module loader or dynamic import.

Evidence: `user/browser/app.rs` (`render_page`, `inline_external_scripts`, `run`,
`relayout`), `user/browser/html.rs`, `user/browser/dom.rs`, `user/browser/css.rs`,
`user/browser/layout.rs`.

## Navigation, schemes and limits

| Item | Value |
|---|---|
| Schemes / built-ins | `about:`, `file://`, `http://`, `https://`; `about:ferrum`/`about:home` plus `about:blank` |
| Limits | URL 512 bytes; 24 history entries; 5 redirects; 1,200,000-byte HTML input; 1 MiB HTTP body |
| HTTP request | `GET`, `Connection: close`, `Accept-Encoding: identity` |
| Redirect policy | HTTP-to-HTTPS allowed; HTTPS-to-HTTP refused (`E_DOWNGRADE`), target never contacted |

Links resolve relative to the current page for `file://` and `http://`; an
HTTPS page must use absolute URLs (relative-reference resolution for an HTTPS
base is not implemented).  `//host/path` is treated as `http://host/path`.  Plain text (`text/plain` or a
non-HTML file) is wrapped into a minimal HTML page with the file or URL stem as
the title.  A failed load never panics: it renders a dedicated error page for
file, network, TLS, HTTP/2 or downgrade failures.  The serial log carries a
machine-readable `[btls]` line three times, then `[browser] url=... status=...
bytes=... title=... ms=... js=scripts/writes/mutations/errors` and a
`[browserjs]` summary.

The chrome has Back/Forward/Reload buttons, a URL field, a mode chip, a page
bar and a status bar.  `Ctrl+L`, `/` and `Tab` focus the URL field;
`Ctrl+R` reloads; `Ctrl+Q` exits with status 0.  Page shortcuts (`space`,
arrows, PageUp/PageDown, Home/End) are dispatched as `keydown` first and can be
cancelled by `preventDefault()`.  There is no built-in screenshot command: the
tests capture the framebuffer through QEMU's monitor and convert PPM to PNG.

Evidence: `user/browser/app.rs` (`load`, `resolve_href`, `key`, `run`),
`user/browser/net.rs` (`MAX_BODY`, redirect and downgrade policy),
`tests/browser/browser_test.py`.

## HTML

`html.rs` is a forgiving tokenizer plus tree builder over the DOM arena:
start/end tags, single/double/unquoted attribute values, comments, doctype and
character references; an implicit `html`/`head`/`body` skeleton that explicit
structural tags merge into; void elements; raw-text content for `script`,
`style`, `title`, `textarea`, `xmp` and `plaintext`; implicit closes for `p`,
headings, `li`, `dt`/`dd`, `option`, table sections and rows/cells (an omitted
`<tbody>` is inserted); misnested formatting end tags close the nearest
matching open element; and EOF truncates the open stack while keeping the
linked tree.

Gaps against HTML5: no adoption-agency algorithm, foster parenting,
template-content insertion mode, form submission encoding, charset sniffing or
UTF-8 document decoding.  Text is byte-oriented and painted with an 8x16 bitmap
font, so this is not a Unicode text stack.

Evidence: `user/browser/html.rs`; `tests/browser/native/engine.html` and
`tests/browser/native_test.py`.

## DOM

`dom.rs` is the single source of truth for scripts, selectors, forms and
events.  It is a heap arena of at most 8192 nodes with stable `u32` ids;
`MAX_TEXT` caps a text node's content at 4 MiB.  Every traversal is
bounds-checked and cycle-guarded; a malformed page or an overflowing script is
refused rather than panicking.

The DOM provides document/element/text/comment/doctype/fragment node kinds,
parent/first/last/next/previous links, cycle-safe `appendChild`, `insertBefore`,
`removeChild`, `replaceChild`, shallow/deep `cloneNode`, fragments (fragment
append moves children and empties the fragment), `innerHTML`/`outerHTML`/
`textContent`/`innerText`, `getElementById`, `getElementsByTagName`,
`getElementsByClassName`, `querySelector(All)`, attribute APIs,
`classList.add/remove/toggle/contains/item/length` and form state (values,
checkbox/radio, selected options, disabled/read-only).

Selectors: tag, `*`, `.class`, `#id`, `[attr]`, `[attr=v]`, `[attr~=v]`,
`[attr|=v]`, `[attr^=v]`, `[attr$=v]`, `[attr*=v]`, descendant/child/adjacent/
general-sibling combinators, `:first-child`, `:last-child`, `:only-child`,
`:nth-child()`, `:first-of-type`, `:last-of-type`, `:empty` and `:root`.

Events bubble from the target through ancestors to `document`; there is no
capture-phase registration.  Event objects expose `type`, `target`,
`currentTarget`, `key`, `defaultPrevented`, `preventDefault()` and
`stopPropagation()`, and `onclick`-style properties are honoured.  The browser
dispatches `click` for pointer input, `keydown` for keyboard input, `input`
when a focused text control changes and `submit` for a submit control or
Enter; `preventDefault()` suppresses anchor navigation and form submission.
Mouse coordinates, pointer events, composition events and focus/blur defaults
are absent.

Evidence: `user/browser/dom.rs`, `user/browser/js.rs` (bindings and dispatch),
`tests/browser/native/engine.html` and `tests/browser/native_test.py`
(DOM creation, insert/remove/replace/clone, fragments, selectors, forms,
programmatic and real-pointer events).

## CSS

The cascade honours origin, `!important`, specificity, source order and inline
style, with inheritance of colour, font, alignment and line-height.  Selector
syntax is listed in the DOM section.  Property groups: `color`, background and
border (longhands/shorthands, width, colour, radius); font size (px/em/rem/%/
keywords mapped to the bitmap font's 1x-4x scales), weight, style and the
`font` shorthand; `text-align`, `text-decoration`, `line-height`; `display`
`block`/`inline`/`inline-block`/`none`/`flex` (`inline-flex` maps to
`inline-block`; `list-item`/`table` map to block); margin/padding longhands and
1-4 value shorthands, width/height, min/max width/height and percentages where
the box has a resolvable basis; and bounded flex (`flex-direction: row|column`,
`gap`, `justify-content: start|center|end|space-between`,
`align-items: start|center|end|stretch`, `flex-grow`).

Bounds: at most 2048 rules, 8192 declarations and 4096 matched declarations
per resolution.  Unknown at-rules, selectors and declarations are skipped; there
is no `@media`, `@supports`, `@font-face` or `@import`.  External
`<link rel=stylesheet href>` files are fetched synchronously from `file://` or
HTTP(S) before scripts and the first cascade, then parsed as author-origin CSS;
a failed fetch is logged to serial and leaves the page without that sheet.
There is no CSS grid, absolute/fixed positioning, transforms,
transitions, animations, gradients, `calc()`, `object-fit`, `box-shadow` or
responsive rule evaluation.

Evidence: `user/browser/css.rs`, `user/browser/style.rs`,
`user/browser/dom.rs` (`external_stylesheets`) and `user/browser/app.rs`
(`inline_external_stylesheets`); `tests/browser/native/engine.html` (cascade
and box/flex checks), `tests/browser/native_test.py`, and
`make test-browser-css` (`tests/browser/site/css.html` + `style.css`).

## Layout and painting

`layout.rs` produces a flat, clipped command list from the flattened tree:
fills, rounded boxes and outlines, bitmap text and image commands.  It walks
block content, inline content and a bounded flex container.  Flex is limited to
row/column with gap, justify, align and grow; there is no wrap, reverse
direction, `order`, `flex-basis: auto` intrinsic sizing or nested flex
measurement pass.

The renderer uses the shared Spleen 8x16 CP437 bitmap font at integer
scales 1x-4x.  Bold
is a second shifted pass, italic a per-row shear and underline a drawn line;
there is no font shaping, kerning, fontconfig or fallback, and text layout is
byte-oriented.  Painting goes through damage rectangles and a backbuffer;
scrolling and clipping apply to real pixels.

Image layout uses CSS `width`/`height` first, then the HTML `width`/`height`
attributes (pixels or percentages), then the decoded intrinsic size.  With one
axis specified, the intrinsic aspect ratio is preserved; width is reduced to
the available content column with proportional height, and height is capped at
4096 px.  `display:inline-block` images share a line with text, and the default
block `<img>` path is also painted.  Pixels use nearest-neighbour scaling and
clipping; only the failure placeholder draws a rounded panel with its `IMG`
label and `alt` text.

Evidence: `user/browser/layout.rs` (`image_box`, `block_image`,
`inline_image`), `user/browser/gfx.rs` (`blit_rgba`, damage, glyph scaling),
`tests/browser/img_test.py` (intrinsic size, attribute size, width-only aspect,
inline-block, scrolling, placeholders).

## Page JavaScript

`js.rs` is a recursive-descent interpreter written for this browser.  It is an
ES5-core language subset plus ES6 class syntax, not an ES5.1 or ES2024
conformance claim, and it is not SpiderMonkey.

Implemented: `var`/`let`/`const` with function and block scopes, closures and
recursion; functions, `arguments`, `return`, `this`, function expressions and
declarations, `new`, prototypes and `instanceof`; class declarations and
expressions with `constructor`, instance methods and static methods (`extends`/
`super` are deliberately rejected); object/array literals, property access,
`length`, common array methods (push/pop/slice/join/indexOf/map/forEach/filter/
reduce/concat/reverse/sort) and common string methods; numbers with `Math`
basics and `toFixed`; `if`/`else`, `while`, `do/while`, `for`, `for-in`,
`switch`, `break`, `continue`, `throw` and `try`/`catch`/`finally`;
`Object.keys`, `hasOwnProperty`, `JSON.stringify`, `parseInt`, `parseFloat`,
`isNaN` and `isFinite`; `setTimeout`/`clearTimeout`/`setInterval`/
`clearInterval`; DOM bindings for document/element properties, selectors,
attributes, `classList`, `style`, tree mutation, `innerHTML`/`textContent`,
form values and event listeners plus `click`; and `getComputedStyle(el)`
exposing the computed colour, background, display, font, alignment,
line-height, box model, width/height and flex direction as strings.

Resource bounds are enforced per runtime: 2,000,000 interpreter steps,
48 call frames, 100,000 array elements, 32,000 objects, 32,000 environments,
2 MiB per string and 64 timers.  A syntax/runtime/timer/listener error is
reported as `[js] ...` and never takes the page down.

Absent: `eval`, `Function(string)`, regular-expression literals, template
literals, arrow functions, destructuring, spread, `class extends`/`super`,
`async`/`await`, generators, BigInt, `for...of`, modules, WebAssembly, JIT,
`fetch`/XHR, workers/service workers, storage, cookies and the History API.

Evidence: `user/browser/js.rs` (header, `MAX_*`, parser and runtime),
`tests/browser/native/engine.html` and `tests/browser/native_test.py`
(closures, prototypes, classes, exceptions, arrays/strings/JSON, timers,
programmatic events and a real tablet click), standalone
`tests/browser/js_test.py` (`document.write` and `document.title`).

## Native Boa runtime (`/disk/bin/js`) is separate

`/disk/bin/js` is a native FerrumOS program linked against a vendored
`no_std + alloc` port of Boa 0.21.1 under `third_party/boa` (runtime glue in
`user/js/`).  It speaks only `int 0x80`, has no libc and no dynamic linker, and
provides an ES2024-oriented language runtime, `console`, `performance`, timers,
bounded in-RAM `localStorage`/`sessionStorage`, HTTP-only `fetch` and a DOM that
can dump a mutated document with `--dump-dom`.  HTTPS there returns "TLS is not
supported".

Boa is **not linked into `/bin/browser`**: `user/programs/browser.rs` declares
only `user/browser/*` modules, with no `boa_engine` extern, so page `<script>`
always runs in `js.rs`.  `make test-dom` is a file-based bridge (a `/disk/bin/js`
script mutates the Boa DOM, writes `dom_out.html`, and the browser renders it),
not live Boa-in-browser scripting.  `make test-nativejs` proves the Boa runtime
itself (ES2024 language, promises, timers, fetch and storage) on the native ABI.

Evidence: `user/programs/browser.rs`, `user/js/*.rs`, `user/js/host.rs`
(HTTPS rejection, storage, fetch), `tests/nativejs/run_tests.py`,
`tests/dom/dom_test.py`, `tests/dom/README.md`.

## HTTPS and the trust store

HTTPS uses the vendored `third_party/tls` workspace, not a hand-written record
layer:

| Component | Detail |
|---|---|
| `ferrum-tls` | rustls 0.23.46 client transport, `default-features = false`, TLS 1.2 + TLS 1.3 |
| Crypto provider | `rustls-rustcrypto` `0.1.0-pre.0` (pure Rust; no ring/aws-lc, no C or assembly provider) |
| Roots / additions | `webpki-roots` Mozilla/CCADB bundle; `--ca <path>` adds one DER anchor, chain/name/expiry checks still enforced |
| Entropy / time | `getrandom` custom backend on the kernel CSPRNG (`SYS_RANDOM`); kernel wall clock (`SYS_TIME`), fail-closed on an unavailable clock |
| Wire | ALPN `h2`, then `http/1.1`; rustls unbuffered API over native `SYS_SOCKET`/`CONNECT`/`SEND`/`RECV` |

Certificate verification is always on: no `dangerous()` verifier, no UI
"proceed anyway" path and no plaintext fallback.  Requests send SNI for DNS
names, `Host` (including a non-default port), ALPN, `Connection: close` and
`Accept-Encoding: identity`.  `Content-Length` and chunked responses are
decoded; bodies over 1 MiB are truncated with the status indicator.  HTTPS
images use the same client.  A TLS failure renders "TLS connection failed" with
the rustls reason; an HTTPS-to-HTTP redirect renders "TLS downgrade blocked" and
the plaintext URL is never contacted.

Gaps: no OCSP, CRL, certificate transparency or revocation check; no client
certificates, session resumption/tickets, ECH, pinning, HSTS, proxy or HTTP
authentication; no gzip/deflate/br decoding.  The crypto provider is pre-release,
upstream warns it is incomplete and not for production, and it is not
FIPS-certified.  `make test-browser-tls` is integration and negative-case
coverage, not an independent security audit.

Evidence: `third_party/tls/Cargo.toml`, `third_party/tls/Cargo.lock`,
`third_party/tls/ferrum-tls/src/lib.rs`, `user/browser/tls.rs`,
`user/browser/net.rs`, `tests/browser/tls_test.py`, `make test-browser-tls`.

## HTTP/2

HTTP/2 is selected only when the verified rustls handshake negotiates ALPN
`h2`.  `user/browser/http2.rs` then owns the connection: client preface, one
SETTINGS frame (`ENABLE_PUSH=0`, `MAX_HEADER_LIST_SIZE=64 KiB`,
`INITIAL_WINDOW_SIZE=1 MiB`), a connection WINDOW_UPDATE, and one `GET` on
stream 1.  HPACK requests use static-table names and raw literal values (no
dynamic indexing, no Huffman encoding); responses are decoded with the full
RFC 7541 static table (61 entries), a dynamic table with eviction, integer and
string decoding, and Appendix B Huffman decoding.

| Resource | Limit |
|---|---|
| Frame payload | 16 KiB |
| HEADERS + CONTINUATION block | 64 KiB |
| Decoded header list | 64 KiB, at most 256 fields |
| HPACK dynamic table | 4 KiB, evicting; a larger size update is an error |
| HPACK integer | 24-bit value, 4 continuation bytes |
| HPACK string | 64 KiB value / 8 KiB name |
| Response body | 1 MiB; exceeding sends RST_STREAM(CANCEL) |
| Frames per response | 200,000 |
| Consecutive receive timeouts | 8 |

The client accepts SETTINGS/SETTINGS ACK, HEADERS + CONTINUATION, DATA,
WINDOW_UPDATE, PING (ACK), RST_STREAM and GOAWAY, and rejects without panicking:
index 0, dynamic indices past the table, truncated/overflowing integers,
Huffman EOS or bad padding, truncated strings, invalid header names/values,
pseudo-headers after regular headers, duplicate/invalid `:status`,
connection-specific headers, DATA before HEADERS or after END_STREAM,
frames interleaved in a CONTINUATION sequence, PUSH_PROMISE after push was
disabled, malformed control frames, a `content-length` mismatch and a
`204`/`304` with a body.  Trailers (a second HEADERS block) are not supported.

Fallback rules: a verified `h2` handshake stays h2; a framing/HPACK failure is
an HTTP/2 protocol error page, never a retry over HTTP/1.1 on that connection.
A server selecting `http/1.1` or no ALPN uses the HTTP/1.1 client.  Any other
ALPN result is a protocol error.  Plain `http://` stays HTTP/1.1; h2c is not
implemented.

Tests: `make test-browser-http2` builds the production `http2.rs` with
`rustc --test` (7 unit tests), drives it over plain TCP and the real
`ferrum-tls` client against a local Python origin, then boots BIOS/QEMU for
ALPN h2, redirects, sequential requests, malformed frames, fallback origins and
certificate failures.  The host TLS gate asserts 20 KiB response headers and a
>300 KiB DATA body; the QEMU matrix covers small pages, redirects, fallback and
malformed input, not large guest-loopback transfers.

Gaps: one stream per connection; no multiplexing, priorities, dependency trees,
server push, trailers, `100-continue`, content coding, cookies, authentication,
proxy/CONNECT, connection reuse/pooling or DNS-over-HTTPS; no HTTP/3/QUIC/QPACK.

Evidence: `user/browser/http2.rs`, `user/browser/hpack_tables.rs`,
`user/browser/net.rs`, `tests/browser/http2/` (`unit_test.py`,
`host_h2_test.py`, `host_tls_test.py`, `http2_test.py`, `h2_server.py`),
`make test-browser-http2`.

## PNG images

`png.rs` is a from-scratch decoder with no crates and no libc.  It accepts the
PNG signature, IHDR, PLTE, up to 32 concatenated IDAT chunks and IEND; bit depth
8; colour types 0 (grey), 2 (RGB), 3 (palette), 4 (grey+alpha) and 6 (RGBA);
non-interlaced images only; stored, fixed-Huffman and dynamic-Huffman deflate
blocks; filters 0 None, 1 Sub, 2 Up, 3 Average and 4 Paeth; straight
(non-premultiplied) alpha blended into the backbuffer; and emits tightly packed
RGBA8, row-major.  Adam7 interlacing is rejected.

Bounds: 4 MiB compressed input, 16 MiB decoded RGBA, 4096 px per axis, with
all lengths and reads checked.  Truncation, bad filters, palette indices past
PLTE, unsupported depth/colour type/interlacing and oversize images return a
stable error code (`signature`, `truncated`, `dimensions`, `bit-depth`, ...).
CRC32 chunk values and the zlib Adler-32 are **not** verified; this is a
correctness gap against the PNG specification, not a security claim.

`image.rs` accepts absolute `http://`, `https://` and `file://` sources and
resolves relative `src` against a `file://` or `http://` page; an HTTPS page
needs an absolute image URL.  Other schemes show the placeholder.  It caches at
most 8 decoded images in a 16 MiB anonymous-mmap arena plus a 4 MiB compressed
fetch buffer.  A repeated URL on the same page is a cache hit; scrolling never
refetches.  The cache never evicts pixels that an earlier display-list command
still references: when it is full, later images stay placeholders.  Page load
is synchronous and bounds image load attempts to 16 per page; HTTP image GETs get up
to 3 attempts 200 ms apart for the TCG/slirp test bench.  HTTP bodies inherit
the client's 1 MiB cap; `file://` reads are capped by the decoder's 4 MiB
compressed limit.

Not implemented: 16-bit samples, interlacing, `tRNS`, gamma/colour profiles,
CRC/Adler verification, APNG/animation, text chunks, JPEG, GIF, WebP, BMP,
SVG, ICO or AVIF; no `srcset`, lazy loading, image maps, CSS background images,
`object-fit` or transitions.

Evidence: `user/browser/png.rs` (`MAX_COMPRESSED`, `MAX_DECODED`, `MAX_DIM`,
error codes), `user/browser/image.rs` (`MAX_IMAGES`, `ARENA_BYTES`,
`FETCH_BYTES`), `user/browser/app.rs` (`load_images`), `tests/browser/img_test.py`,
`tests/browser/make_img_fixtures.py`, `make test-browser-img`.

## Blitz is a separate reference renderer

`third_party/blitz` pins upstream Blitz
`165d698c31d00b9614664dddfbb865ff030948b3` (`0.3.0-beta.4`, 2026-11-22) and
builds a **headless** HTML/CSS renderer from `blitz-html`, `blitz-dom`
(Stylo/Taffy/Parley), `blitz-paint` and `anyrender_vello_cpu` (CPU Vello).  One
DejaVu Sans face is embedded, so the guest needs no fontconfig or system font
directory; no `blitz-shell`, winit, wgpu, `blitz-net`, reqwest, JavaScript layer
or GPU backend is built.

The guest path is a tiny dynamically linked glibc launcher that `dlopen`s
`/disk/lib/libblitz_ferrum.so` and calls `blitz_render_file`.  The shared
object's PT_LOAD span is larger than the 4..16 MiB Linux image window, so
ld.so's high-arena `dlopen` path is the only viable Linux-ABI route.  The test
renders `tests/blitz/fixture.html` at 640x480, extracts the P6 PPM and requires
it to be byte-identical to the host reference render.

Blitz is **not** linked into `/bin/browser`, not invoked by it and not part of
the OS image.  It has no window, input, GPU, network/TLS, JavaScript, DOM APIs,
system fonts or interaction; it renders one local file and exits as a Linux
task.  `make test-blitz` / `make test-blitz-host` / `make test-blitz-uefi` are
outside `make test` because the first run fetches and builds the pinned
dependency graph.

Evidence: `third_party/blitz/PIN`, `third_party/blitz/proto/Cargo.toml`,
`third_party/blitz/proto/src/lib.rs`, `third_party/blitz/launcher.c`,
`tests/blitz/README.md`, `tests/blitz/host_test.py`, `tests/blitz/guest_test.py`,
`make test-blitz*`, `tools/check_native_browser.py`.

## Test map

`make test-browser` covers `about:ferrum`, `file://`, Back, PageDown, a clean
HTTPS failure, an HTTP 200 page and Ctrl+Q.  `make test-browser-css` checks a
synchronous external `<link rel=stylesheet>` fetch and cascade.
`make test-browser-native` runs the 71-check DOM/HTML/CSS/JS suite plus timers,
a real click and flex pixels, and
`make test-browser-native-abi` checks the static ELF.  `make test-browser-tls`
and `make test-browser-http2` cover the TLS and HTTP/2 matrices;
`make test-browser-img` covers PNG decoding/painting; `make test-dom` and
`make test-nativejs` cover native Boa and the DOM dump bridge;
`python3 tests/browser/js_test.py` and `make test-blitz*` are the standalone JS
and Blitz checks.  All guest targets use QEMU TCG without `/dev/kvm`; no
physical-hardware browser validation is claimed.

## Explicit non-claims

* Not Firefox, Zen, Gecko, Servo, WebKit, Blink, Chromium or SpiderMonkey; no
  Firefox/Zen parity, modern-web compatibility or full HTML5/CSS/DOM/CSSOM/
  ECMAScript conformance; not a Wayland/X11 client, GTK/WebKit, Linux-ABI
  subprocess or sandboxed multi-process browser.
* No GPU compositor, canvas/WebGL, IME, accessibility tree, PDF, media
  playback, extensions, bookmarks sync, private browsing or profile system.
* No cookies, storage, CORS, CSP, service workers, `fetch`, XHR, WebSocket or
  History API in page scripts.
* No HTTP/3/QUIC, HTTP/2 multiplexing/push/trailers, gzip/br decoding, proxy,
  HSTS or revocation checking; no JPEG/GIF/WebP/SVG/animation and no PNG
  CRC/Adler validation.
* The TLS suite is integration evidence, not a cryptographic audit.
