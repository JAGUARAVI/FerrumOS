# The in-tree Ferrum browser and its PNG subset

`/bin/browser` is the ring-3, `no_std` browser in this tree.  It owns the
framebuffer, parses HTML, applies a small CSS cascade, lays out block/inline
content, runs an ES5-subset page-script interpreter and speaks plain HTTP/1.1
and `file://`.  It is **not** Firefox, Gecko, Servo or SpiderMonkey, and it is
not a Wayland/X11 client.  See `docs/BROWSER_ENGINES.md` for the engine
comparison and `AGENTS.md` for the wider environment boundary.

## Images: what is implemented

`user/browser/png.rs` is a from-scratch PNG decoder (no crates, no libc).  A
page `<img src=...>` is fetched, decoded to RGBA8, cached for that page and
painted through the normal display list, so clipping and scrolling apply to
real pixels.

Supported PNG input:

| Feature | Supported |
|---|---|
| Signature and chunk framing | yes; IHDR, PLTE, IDAT (up to 32 chunks, concatenated), IEND |
| Bit depth | 8 only |
| Colour types | 0 grey, 2 RGB, 3 palette, 4 grey+alpha, 6 RGBA |
| Interlacing | no (Adam7 is rejected) |
| Compression | zlib/deflate with stored, fixed-Huffman and dynamic-Huffman blocks |
| Filters | 0 None, 1 Sub, 2 Up, 3 Average, 4 Paeth |
| Alpha | straight (non-premultiplied); translucent pixels are blended into the backbuffer |
| Output | tightly packed RGBA8, row-major |

Bounds and failure policy:

* IDAT payload: at most **4 MiB** compressed.
* Decoded pixels: at most **16 MiB** RGBA (4,194,304 pixels).
* Dimensions: at most **4096x4096** per axis; the pixel cap means a full
  square is at most 2048x2048 RGBA.
* Chunk lengths, segment counts and all reads are bounds-checked; truncation,
  over-subscription in Huffman tables, bad filters, palette indices past PLTE,
  unsupported bit depths/colour types/interlacing and oversize images return a
  stable error code (`signature`, `truncated`, `dimensions`, `bit-depth`, ...)
  instead of panicking or allocating unbounded memory.
* CRC32 chunk values and the zlib Adler-32 are **not** verified.  Chunk
  framing/lengths are checked.  This is a correctness gap against the PNG
  specification, not a security claim.

## Fetching and caching

`user/browser/app.rs` resolves `src` against the page URL:

* Absolute `http://` and `file://` URLs are used as-is.
* Relative references work for both schemes (`src="quad.png"`, `/path/x.png`,
  and `file:///disk/...` pages resolving relative names in `/disk`).
* `https://` sources are refused with `err=tls`; no TLS handshake is attempted.
* `data:` and other schemes show the placeholder.

`user/browser/image.rs` owns a per-page cache: at most **8** decoded images in
a **16 MiB** anonymous-mmap arena, plus a 4 MiB compressed fetch buffer.  A
scroll or repaint reads the decoded pixels and never refetches or re-decodes.
Repeated URLs on the same page are cache hits.  If the cache/arena is exhausted
the remaining images stay placeholders rather than silently evicting pixels
that earlier display-list commands still reference.  Image fetches are bounded
to 16 attempts per page; HTTP uses the existing `net::http_get` conventions and
adds at most 3 bounded attempts (200 ms apart) because the TCG/slirp test bench
occasionally drops a back-to-back SYN.  HTTP bodies inherit the client's 1 MiB
`MAX_BODY` cap; `file://` reads are capped at the decoder's 4 MiB compressed
limit.  There is no asynchronous image queue: page load remains synchronous,
with the same timeouts as page fetches, so the window cannot hang forever, but a
slow image delays the first paint of that page.

## Layout and painting

* CSS `width`/`height` (pixels or percentages) win over the HTML `width` and
  `height` attributes, which are parsed for pixel or percentage values.
* With neither set, the intrinsic decoded size is used.
* With only one axis given, the intrinsic aspect ratio is preserved.
* Width is capped to the available content column (the height scales with it);
  height is capped at 4096 px.
* `display:inline-block` images go through the inline layout path and share a
  line with text; the default `<img>` block path is also painted.
* Real pixels are drawn with nearest-neighbour scaling and clipping through
  `gfx::blit_rgba`.  Rounded-corner clipping is **not** applied to decoded
  pixels; only the failure placeholder is drawn rounded.
* On any load/decode failure, or for missing/unsupported sources, the existing
  dark placeholder, its `IMG` label and the `alt` text are drawn.  The failure
  is logged as `[browserimg] error idx=... err=...` and never crashes the
  browser.

## Test evidence

`make test-browser-img` (BIOS, i440fx + e1000 + TCG) serves `tests/browser/site/`
over HTTP and injects the same fixtures plus `img-file.html`, `img-bad.html` and
the broken payloads into FerrumFS with `hostfs`.  It asserts via QEMU
screenshots and serial diagnostics:

* RGB 4-quadrant + magenta centre, palette, greyscale, RGBA-alpha and
  grey+alpha pixels at the expected rectangles, including a scaled width-only
  image;
* explicit filters 0..4, stored-deflate and fixed-Huffman fixtures, plus the
  dynamic-Huffman images Pillow emits;
* intrinsic palette size, 128x128 attribute size, inline-block path, cache hits,
  and no image refetch on PageDown;
* relative `file://` resolution (`file:///disk/img-file.html` +
  `src="quad.png"` -> `/disk/quad.png`);
* truncated, non-PNG, missing, 4097px and 16-bit inputs produce the specific
  error codes and placeholders with visible `IMG`/`alt` text;
* Ctrl+Q exits 0.

Screenshots: `build/browser-img-http.png`, `build/browser-img-scroll.png`,
`build/browser-img-file.png`, `build/browser-img-bad.png`,
`build/browser-img-shell.png`; log: `build/browser-img-test.log`.
Fixture generator: `tests/browser/make_img_fixtures.py` (Pillow plus explicit
filtered/stored/fixed PNG construction; both are host-only fixture tools; the
guest decoder is independent).

`make test-browser` remains the general GUI regression (HTML/CSS, `file://`,
HTTP, links, scrolling, TLS refusal).

## Explicit non-claims

* This is a **PNG subset decoder**: no 16-bit samples, interlacing, tRNS,
  gamma/colour profiles, CRC validation, text chunks or APNG/animation.
* No JPEG, GIF, WebP, BMP, SVG, ICO or AVIF decoding.
* No responsive `srcset`, lazy loading, image maps, background images, CSS
  `object-fit`, transitions or rounded clipping of real pixels.
* No TLS/HTTPS and no certificate store.  `https://` is refused explicitly.
* No SpiderMonkey/Gecko/Firefox parity, no modern DOM/event loop, no GPU
  compositor, no libc and no external image library.
