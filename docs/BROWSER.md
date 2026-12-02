# The in-tree browser: DOM, CSS, JavaScript, TLS and HTTP/2

The in-tree browser is a freestanding Rust program on the native FerrumOS ABI,
with its own forgiving HTML parser, heap-backed DOM arena, CSS cascade and
block/inline/bounded-flex layout, a vendored rustls TLS client, a bounded
HTTP/2/HPACK client and a PNG subset decoder.  The shipping build is:

| Build | Page JavaScript | UI | Cap |
|---|---|---|---|
| `/bin/browser` | vendored no_std **Boa 0.21.1** (`boajs.rs`) | kernel framebuffer / `SYS_INPUT`, or native Wayland xdg_toplevel | 6 MiB |

`/bin/browser` is packed into the embedded initrd and is also launched by the
native desktop shell as an external Wayland client.  It speaks only the
FerrumOS native syscall table.  The older compact `js.rs` interpreter remains
in the tree as an alternate source but is not the shipped build.

**The browser is not Firefox, Zen, Gecko, Servo, WebKit, Blink or
SpiderMonkey.**  It embeds Boa, not SpiderMonkey, V8 or JavaScriptCore.  It
does not load a shared renderer, use GTK/WebKit/Blitz, or run as a Linux-ABI
process.  The tested engine is a deliberate subset; the boundaries are listed
below and in `docs/COMPAT.md`.

## Binary and native-ABI proof

`/bin/browser` is produced by `user/build.sh` from `user/browser/main.rs` with
`--cfg ferrum_https --cfg ferrum_boa_host` and links the vendored
`ferrum-tls` rlib.  It is a static `ET_EXEC` image whose entry is
`USER_BASE + 4 MiB` (`0x10000400000`); it has no `PT_INTERP`, `PT_DYNAMIC`,
`NEEDED` libraries or undefined symbols.  It links
`build/boa/libboa_engine.rlib`, the Boa `std` shim, and `user/js/heap.rs`; the
shim owns the panic/global-allocator lang items, so `ferrum_heap` is not linked.
The build enforces a 6 MiB cap on the ~5.7 MiB image.

The Boa build's allocator first reserves up to 24 MiB from `brk` (bounded by
`USER_HEAP_LIMIT`, leaving the 2 MiB user stack untouched) and falls back to
anonymous mmap chunks only if that region is exhausted.  This keeps the 32 MiB
anonymous-mmap window free for the framebuffer backbuffer, page images and
Wayland shm buffers: the image cache is bounded to 8 MiB decoded RGBA plus a
4 MiB compressed-PNG scratch buffer, and the framebuffer path allocates a
damage-tracked backbuffer.  `--ca <path>` adds one DER trust anchor.

`make test-browser-native-abi` is a host-only guard over
`build/user/browser.elf` and `user/browser/*.rs`: `ET_EXEC` at `0x10000400000`,
no `PT_INTERP`/`PT_DYNAMIC`/`NEEDED`/undefined symbols, size at most 6 MiB, no
`blitz`/`libgtk`/`libwayland-client`/`ld-linux`/`libc.so.6`/`libX11`/
`libwebkit` strings, and no `blitz`, `dlopen`, `spawn_linux`, `linux::spawn`,
`third_party/blitz`, `wry` or `webkit2` hook in `user/browser/*.rs`.
`tests/browser/boa_test.py` repeats the static-ELF/interpreter/dynamic/undefined
checks on `/bin/browser` and enforces the same 6 MiB cap.  These are
static/source evidence, not a runtime syscall-dispatch proof.

**PMM metadata and the initrd.**  Putting the 5.7 MiB Boa browser into the
embedded initrd raises the kernel image to about 13.4 MiB and `__kernel_end` to
about `0x202c000`.  The old PMM placed its bitmap at a fixed preferred 32 MiB
(`0x2000000`), inside that image, and overwrote kernel data.  Main now derives
`__kernel_start..__stack_top`, rejects any overlap, and reserves the loader's
full 64 MiB kernel window; metadata lands at 80 MiB (`0x5000000`) while the
16-80 MiB growth bound and the Linux 4-16 MiB window stay intact.  With that
fix the full Boa browser is back in the embedded initrd as `/bin/browser`; the
temporary `/disk/bin/browser-boa` staged variant and its 12 MiB cap are gone.
The integrated tree builds a 13,563,168-byte kernel with
`__kernel_end 0x2051000` / `__stack_top 0x20d1000` and a 5,702,448-byte
`/bin/browser`.  `make test-pmm` proves 50 checks against metadata at 80 MiB,
and the normal boot/browser/desktop gates exercise the larger initrd.

Evidence: `kernel/src/pmm.rs` (`kernel_reserved_range`, `find_bitmap_region`),
`user/build.sh` (`browser`, validation cap), `user/browser/main.rs`
(`user_main`, `rt::mmap`), `tools/mkinitrd.py`, `tools/check_native_browser.py`,
`tests/browser/boa_test.py`, `make test-browser-native-abi`, `make test-browser-boa`.

## Page pipeline

```text
page bytes -> html.rs (tokenizer/tree builder) -> dom.rs (heap arena)
           -> css.rs (cascade) -> dom::flatten() -> layout.rs (Cmd list)
           -> gfx.rs (backbuffer) -> framebuffer blit or wl_shm commit
      boajs.rs (Boa) runs inline/external scripts, DOM bindings, events
      and timers; js.rs is the alternate compact interpreter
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
scheduler, module loader or dynamic import.  This is the main reason a large
modern framework bundle (for example React/Next.js) cannot paint promptly: all
chunks are executed in Boa before the first layout, rather than hydrating a
prerendered DOM after paint.

Evidence: `user/browser/app.rs` (`render_page`, `inline_external_scripts`, `run`,
`relayout`), `user/browser/html.rs`, `user/browser/dom.rs`, `user/browser/css.rs`,
`user/browser/layout.rs`, `user/browser/boajs.rs`.

## Native Wayland toplevel

`FERRUM_WAYLAND=/run/wayland-0 /bin/browser [url]` or
`/bin/browser --wayland /run/wayland-0 [url]` makes the browser an
ordinary native-ABI xdg_toplevel on the in-tree `wl_shm` compositor instead of
a framebuffer program.  `user/browser/wayland.rs` implements a bounded client:

* `wl_display`/`wl_registry`/`wl_compositor`/`wl_shm`/`wl_seat`/`wl_output`
  and `xdg_wm_base`/`xdg_surface`/`xdg_toplevel`; no libwayland, libxkbcommon,
  libinput, GTK, EGL/GBM/dmabuf or X11.
* One memfd pool with two XRGB8888 buffers and a fixed maximum size, created by
  `memfd_create` + `ftruncate` + `mmap_fd` and shipped with `SCM_RIGHTS`.
  The compositor owns placement/focus/click-to-raise and its software cursor;
  the browser composes its normal chrome and page into the shm buffer.
* Initial no-buffer commit, `xdg_toplevel.configure` +
  `xdg_surface.configure(serial)`, `ack_configure`, buffer release and
  configure-driven resize/recreate.  The compositor's `set_maximized` path is
  exercised by F11; the restored size is 960x640 by default and is clamped to
  the output.
* `wl_pointer` enter/motion/button/axis -> the browser's input queue
  (absolute pointer, wheel scroll), `wl_keyboard` enter/leave/key/modifiers ->
  ASCII/evdev translation, and `xdg_toplevel.close` -> clean exit.  The
  kernel console is not the UI; `SYS_GUI(true)` only suppresses the console
  input path.
* Frame presentation uses `wl_surface.attach` + `damage_buffer` + `commit`
  only for the dirty rectangle.  A newly used buffer is fully redrawn first,
  and a frame is skipped (kept dirty) while both buffers are compositor-owned.

On an xdg configure the compositor buffer is recreated at the new size and
`App::on_resize` calls `gfx::resize_logical`, then reflows the page.  This is
required: the shm buffer is 1280x800 after F11 while the maximum-size
backbuffer keeps a 1280-pixel stride, and without updating the logical
width/height the browser composed only the old 960x640 rectangle and left the
new columns uninitialised.  The desktop gate checks the far right of the
maximized toolbar, page and status bar, not just the top-left pixels.

An optional compact build can still compile `app.rs` with a no-op Wayland
backend; the shipped `/bin/browser` always links the real backend.  The
desktop shell's launcher tile (and `Super+B`) spawns the initrd
`/bin/browser` with `FERRUM_WAYLAND`/`--wayland`, then reaps it non-blocking
and logs `DESKTOP-BROWSER-EXIT`; the shell has no foreign-toplevel protocol, so
the browser owns its own close box/keyboard lifecycle and is not tracked in
the shell taskbar.

Tests: `make test-browser-desktop` launches it from the desktop, requires a
mapped 960x640 shm buffer, real QMP pixels, pointer button, wheel/axis, F11
maximize/restore, keyboard PageDown scrolling, Esc close and child reap.
`tests/screenshots/evidence-2026-11-24-browser/` holds the frames.  This is
software composition on an x86_64 test bench, not GPU or hardware evidence.

## Native webview component (M1)

**Design memo — is a native webview needed?**  Not for browsing.  The
shipping native browser already covers general browsing, and Firefox 160.0.1
on the Wayland compositor covers the modern-web target.  A second browser
engine or a Chromium/WebKit/Electron embedding layer would duplicate the
engine, the security surface and the test matrix without improving browsing.

A webview *is* useful as an **embeddable app component**: local documentation
and help, OAuth/login pages, Settings/About panes and native apps that need a
trusted HTML/CSS/JS surface without shipping their own parser or opening a full
browser window.  The right M1 is therefore a host adapter over the existing
engine, not a browser with the chrome hidden and not a WebKitGTK Linux-ABI
process.  A WebKitGTK backend could be a later optional
Linux-ABI/PAM-session component; it is a design note only, is not the native
claim, and is not implemented here.

The M1 binary is `/bin/webview` (`user/webview/main.rs` + `view.rs`), staged in
FFS2 rather than the embedded initrd.  It reuses the browser modules directly
(`html`, `dom`, `css`, `style`, `layout`, `boajs`, `image`, `png`, `net`,
`tls`, `fs`, `gfx`) and the same bounded native Wayland toplevel backend
(`user/browser/wayland.rs`, initialised through `init_app` with app id
`ferrum.webview`).  The host component owns only:

* one chrome-less xdg_toplevel at 960x640, resizable by xdg configure
  (F11 maximize/unmaximize is the tested resize path) and clean close;
* `file://` and bounded `http://`/`https://` loads through the existing
  loader/scheme rules; HTTPS uses the same `net::http_get` + rustls path as
  the browser (its certificate/hostname matrix is `make test-browser-tls`);
  plain text is wrapped as a document and unsupported schemes/missing
  files/HTTP/TLS failures render a real error page;
* pointer click/focus, keyboard text/Enter/Backspace, wheel and PageDown
  scrolling, and a bounded 16-entry back history;
* the native kernel text clipboard (`SYS_CLIPBOARD_SET`/`GET` 43/44, 4 KiB)
  via Ctrl+A/C/V; this is the system clipboard shared by native FerrumOS
  programs, not a Wayland `wl_data_device` selection;
* a bounded JS<->native string bridge: page code calls
  `ferrum.postMessage(string)` and the host calls the page's
  `ferrumOnNative(string)` handler.  It is not an RPC, DOM proxy or a general
  object bridge.  The bridge is compiled only with `--cfg ferrum_webview`;
  `/bin/browser` does not link it.

The view is not a browser: no tabs, address bar, bookmarks, downloads,
extensions, profile or browser chrome.  It is also not WebKit/Chromium/Electron
parity, a sandboxed multi-process renderer, a network/TLS audit, or a GPU
compositor.

Evidence: `make test-webview` boots BIOS + q35 + virtio-gpu, maps the real
toplevel and drives a real HTML/CSS/JS fixture (`tests/webview/site/`) through
QMP pixels, pointer clicks, keyboard typing, wheel scroll, F11 resize, a
JS->native click message, native->JS delivery, a local HTTP fixture
(`tests/webview/http/`), file navigation/back, a missing-file error page and
Escape close.  It then exits the view and runs `/bin/clipread` to prove the
copied text survived in the kernel clipboard.  The gate is BIOS-only, matching
the existing native desktop/browser-desktop gates; there is no UEFI or
physical-hardware claim.  Recorded QMP frames and hashes are in
`tests/webview/evidence-2026-12-02/`.

## Navigation, schemes and limits

| Item | Value |
|---|---|
| Schemes / built-ins | `about:`, `file://`, `http://`, `https://`; `about:ferrum`/`about:home` plus `about:blank` |
| Limits | URL 512 bytes; 24 history entries; 5 redirects; 1,200,000-byte HTML input; 1 MiB HTTP body |
| HTTP request | `GET`, `Connection: close`, `Accept-Encoding: gzip, deflate, identity` |
| Content coding | gzip, zlib (`deflate`) and raw DEFLATE decoded after de-chunking; 1 MiB plaintext cap |
| Redirect policy | HTTP-to-HTTPS allowed; HTTPS-to-HTTP refused (`E_DOWNGRADE`), target never contacted |

Links and subresources resolve relative to the current page for `file://`,
`http://` and `https://`; scheme-relative `//host/path` inherits the page
scheme (https pages stay on https).  Plain text (`text/plain` or a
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

The shipping `/bin/browser` uses `boajs.rs` and the vendored no_std Boa 0.21.1
engine.  The alternate compact build uses `js.rs`, a recursive-descent
interpreter; the same DOM, events, timers and page pipeline drive both.
Neither is SpiderMonkey or a modern-web conformance claim.

### Compact interpreter (alternate build, not shipped)

`js.rs` is an ES5-core language subset plus ES6 class syntax.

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

### Boa engine (`/bin/browser`)

The shipping browser links the vendored `no_std + alloc` port of Boa 0.21.1
(`third_party/boa`, `build/boa/libboa_engine.rlib`).  Its `std` shim owns the
panic/global-allocator lang items; allocation is forwarded to
`user/js/heap.rs`, whose `rt::mmap` is a browser-local brk arena (with an mmap
fallback).  It speaks only the native syscall table: no libc, ld.so, Linux
syscalls, `spawn_linux` or dynamic loader.  The full binary is packed into the
embedded initrd, so the desktop launcher spawns `/bin/browser` with no staged
fallback.

`user/browser/boajs.rs` is the live bridge.  It installs the shared
`user/js/dom.js` wrapper layer and implements its primitives over the browser
DOM: create/append/insert-before/remove, attributes, text, cloned nodes,
fragments, selectors, serialization, doctype, form value/checked state,
`getComputedStyle()` from the resolved `Style`, and page `document.write` /
`document.title`.  Boa supplies the language, job queue, GC and ES2024
semantics; `setTimeout`/`setInterval` callbacks live in a bounded JS timer map
and are drained from the browser's repaint loop.  Browser-generated input
events call the same JS `dispatchEvent` path as programmatic events, with
bubbling and `preventDefault()`.  `console.log` keeps the `[jslog]` marker and
script errors are reported as `[js] page script error: ...` without taking the
page down.

Static pages with no `<script>` elements do not instantiate a Boa context at
all, so navigation between scriptless pages does not accumulate engine state.
The vendored Boa `MapLock`/`SetLock` finalizers now use a non-panicking
`try_downcast_mut`: GC can finalize a stale iterator lock while the container
is still borrowed, and the upstream `downcast_mut` panicked (`BorrowMutError`)
on the live `test-browser` HTTP navigation sequence.  Skipping that unlock can
retain empty map/set slots but never aborts the browser.

`make test-browser-boa` boots the initrd `/bin/browser` and runs the 71-check
`tests/browser/native/engine.html` suite: DOM creation/
insert/remove/clone/fragments/selectors, malformed HTML, forms, programmatic
input/key/click/submit events, closures/prototypes/classes/exceptions,
arrays/strings/JSON, timers, `document.write` and `document.title`, plus QMP
pixels for flex and painted boxes.  It also hosts the static-ELF/no-Linux-hook
preflight against `build/user/browser.elf`.  `make test-dom` remains the
separate file-based `/disk/bin/js` DOM dump bridge; `make test-nativejs` proves
the runtime CLI.

Boa is substantially slower than the custom interpreter on large scripts
under TCG: an 804 KiB Next.js bundle set was still executing after 420 s and
had not reached first paint.  The browser therefore does not yet provide
progressive rendering/async script scheduling; this is a performance gap, not
a claim of modern-web compatibility.

Evidence: `user/browser/boajs.rs`, `user/browser/main.rs`, `user/js/dom.js`,
`user/js/heap.rs`, `tests/browser/boa_test.py`, `make test-browser-boa`,
`third_party/boa/PORTING.md`.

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
`Accept-Encoding: gzip, deflate, identity`.  `Content-Length` and chunked
responses are decoded, then gzip/zlib/raw-DEFLATE bodies are expanded into a
bounded scratch arena (1 MiB plaintext); bodies over 1 MiB are truncated with
the status indicator.  HTTP/2 checks `content-length` against the encoded wire
size before decoding.  HTTPS images use the same client.  A TLS failure renders
"TLS connection failed" with the rustls reason; an HTTPS-to-HTTP redirect
renders "TLS downgrade blocked" and the plaintext URL is never contacted.

Gaps: no OCSP, CRL, certificate transparency or revocation check; no client
certificates, session resumption/tickets, ECH, pinning, HSTS, proxy or HTTP
authentication; no `br` (Brotli) decoding.  The crypto provider is pre-release,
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
resolves relative `src` against a `file://`, `http://` or `https://` page
(scheme-relative `//host/x` inherits the page scheme).  Other schemes show the
placeholder.  It caches at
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
`make test-browser-external` boots BIOS + QEMU slirp and loads the live
`https://example.com/` (DNS, TCP, TLS 1.3, ALPN h2, HTTP/2, paint) and asserts
QMP pixels; it skips with the failing host layer when this machine has no
outbound network.
`make test-browser-native` runs the 71-check DOM/HTML/CSS/JS suite plus timers,
a real click and flex pixels, and
`make test-browser-native-abi` checks the static ELF.  `make test-browser-boa`
requires the Boa startup marker and runs the same 71 checks in `/bin/browser`.
`make test-browser-desktop` drives that initrd build as a Wayland xdg_toplevel
with QMP pixels, pointer, wheel, F11, keyboard scroll and close.  `make
test-webview` drives the chrome-less `/bin/webview` component through file/HTTP
pages, QMP pixels, input, the kernel clipboard, the JS bridge, navigation/back,
an error page, resize and close.  `make
test-browser-tls` and `make test-browser-http2` cover the TLS and HTTP/2
matrices; `make test-browser-img` covers PNG decoding/painting; `make test-dom`
and `make test-nativejs` cover native Boa and the DOM dump bridge;
`python3 tests/browser/js_test.py` and `make test-blitz*` are the standalone JS
and Blitz checks.  All guest targets use QEMU TCG without `/dev/kvm`; no
physical-hardware browser validation is claimed.

## Live external sites (2026-11-27, BIOS + QEMU TCG + slirp)

Guest outbound networking works through QEMU user-mode networking
(`-nic user,model=e1000`): the guest resolves through slirp's DNS at
`10.0.2.3`, opens TCP to the public Internet and completes real TLS
handshakes.  No certificate check is relaxed and no `--ca` anchor is used;
the `webpki-roots` bundle (114 anchors) verifies the sites.

| URL | Result (serial) | Guest-measured paint |
|---|---|---|
| `http://example.com/` | 200, `title=Example Domain` | renders |
| `https://example.com/` | TLS 1.3, ALPN h2, 200, 577 B, `title=Example Domain` | viewport 686,080 px, 4 colours, dominant `#0d1117`, 0.54% non-background, 3,681 bright px; body region 7.99% non-background |
| `https://www.google.com/` | TLS 1.3, ALPN h2, 200, 89,530 B, `title=Google`, `js=10/0/6/0` | 92 colours, 145,657 bright px; Google logo PNG decoded (100,096 B cache) |
| `https://en.wikipedia.org/wiki/Main_Page` | TLS 1.3, ALPN h2, 200, 267,300 B, `title=Wikipedia, the free encyclopedia`, `js=4/0/0/2` | PNG thumbnails decode, SVG/JPEG rejected (`err=signature`); first paint not captured inside 300 s under this host's TCG load (16 synchronous image fetches plus page scripts) |
| `https://en.wikipedia.org/wiki/Ferrum` | TLS 1.3, ALPN h2, 200, 61,698 B, `title=Ferrum - Wikipedia`, `js=5/0/2/2` | 47 colours, page bar `3668 px`; frame captured at +178 s |

`make test-browser-external` is the gate for the `https://example.com/` row:
`RESULT: PASS`, 16/16 checks, evidence in
`tests/browser/evidence-2026-11-27/browser-external-example-com.png`.
Per-site frames from the same build are in the same directory
(`browser-external-google-com.png`, `browser-external-wikipedia.png`, the
latter being the `wiki/Ferrum` article because `Main_Page` did not finish
painting inside the capture window).

Two userland fixes were needed for these pages and are now part of the
client:

* HTTPS subresource resolution: `/static/x`, `//host/x` and relative paths
  now resolve against an `https://` base (they previously logged
  `[browserimg] error ... err=url` for every image and stylesheet).
* Framebuffer restore: fd 1 is the kernel text console, which paints and
  scrolls the whole framebuffer, so each diagnostic line buried the composed
  page until an unrelated full-damage event.  The browser now re-presents its
  backbuffer from a write hook once the first frame has been shown, so the
  page is on screen as soon as the first composed frame exists instead of
  waiting for a later input/clock event.

Limits of this evidence: it is not layout parity.  Google's home page renders
as unstyled text columns (the CSS subset has no full flex/grid/custom
properties), Wikipedia's Vector 2022 theme is flattened, non-Latin text has no
font fallback (glyphs print as `?`), and SVG/JPEG/GIF/WebP images stay
placeholders.  The page load is synchronous, so a page with many images (for
example Wikipedia) opens one TLS connection per image and its first paint can
take minutes under TCG; wall-clock timing varies with host CPU load.  This is
live-Internet reachability and paint evidence, not a modern-web compatibility
claim.

## Real-page evidence and its limits

The 2026-11-24 probe loaded a saved `en.wikipedia.org/wiki/Ferrum` document
(62,934 bytes) and the prerendered `react.dev` home page (247,395 bytes, script
elements removed) from a local HTTP mirror at `10.0.2.2:8000`.  QEMU external
TCP was unavailable, so this is offline mirror evidence, not live-Internet
evidence.  Frames are in
`tests/screenshots/evidence-2026-11-24-browser/`.

* **Wikipedia**: HTTP 200, title `Ferrum - Wikipedia`, article and link text
  readable after scrolling, 3,668 px logical page.  Boa executed five page
  scripts and logged two errors (`TypeError: cannot convert 'null' or
  'undefined' to object`, `SyntaxError: expected token ';', got ':'`) while
  the document still painted.  The completion line was `js=5/0/2/2`
  (scripts/writes/mutations/errors), not the earlier `js=0/0/0/0` reading.
  The
  render is not visual parity: the dark default background replaces Vector
  2022's light theme, its grid/sidebar is flattened into the main column,
  SVG logos/icons become `IMG` placeholders, and hidden search/footer/TOC
  material and a fragment of a `<script>` configuration string appear in the
  flow.  The CSS cascade is partial, not a Vector 2022 implementation.
* **React (dynamic)**: the real page's script set is 804 KiB of Next.js
  chunks.  The probe logged `[js] external script: fetch error` and never
  reached the `[browser]` completion line; the neutral captured frame has six
  colours.  Synchronous script inlining plus external-network failure is the
  blocker, not a React/DOM claim.
* **React (prerendered)**: with scripts stripped, the hero, headings, inline
  code chips and a code sample paint from the real markup.  The header nav,
  sidebars, TOC and SVG logos are missing or placeholders; the background is
  the browser default; the 8x16 bitmap face, partial flex/grid and code-block
  whitespace differ from the site.  It is a meaningful partial render, not
  layout parity.

These frames are evidence for the engine's real-page behavior on the local
mirror only.  They do not establish Chrome/Firefox compatibility, full CSS,
SVG, fonts or modern framework support.

## Explicit non-claims

* Not Firefox, Zen, Gecko, Servo, WebKit, Blink, Chromium or SpiderMonkey; no
  Firefox/Zen parity, modern-web compatibility or full HTML5/CSS/DOM/CSSOM/
  ECMAScript conformance.  The native Wayland backend is a bounded
  `wl_shm`/xdg_toplevel client for the in-tree compositor; there is no
  libwayland, EGL/GBM/dmabuf, X11, GTK/WebKit or sandboxed multi-process
  browser.
* No GPU compositor, canvas/WebGL, IME, accessibility tree, PDF, media
  playback, extensions, bookmarks sync, private browsing or profile system.
* No cookies, storage, CORS, CSP, service workers, `fetch`, XHR, WebSocket or
  History API in page scripts.
* No HTTP/3/QUIC, HTTP/2 multiplexing/push/trailers, gzip/br decoding, proxy,
  HSTS or revocation checking; no JPEG/GIF/WebP/SVG/animation and no PNG
  CRC/Adler validation.
* The TLS suite is integration evidence, not a cryptographic audit.
