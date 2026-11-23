# Browser engine options

This is a decision record for the shipping FerrumOS browser. The rule is
simple: **`/bin/browser` is 100% native FerrumOS ABI in Rust** (`int 0x80`),
with its own DOM, HTML parser, CSS cascade/layout/paint and JavaScript engine.
Blitz, Boa, QuickJS, Servo and Firefox are research/reference paths unless
they are ported to the native ABI and linked into that browser; none of them is
a hidden Linux-ABI renderer behind the native browser.

## Summary

| Engine | Language / JS | Runtime needs | Native `no_std`? | DOM / Web APIs | Realistic FerrumOS path |
|---|---|---|---|---|---|
| In-tree native engine | Rust, own DOM/CSS/JS | heap arena, native ABI (`int 0x80`/native syscall) | yes | hand-written DOM/CSS/JS | **shipped** in `/bin/browser`; see `docs/BROWSER_NATIVE_ENGINE.md` |
| **Blitz** | Rust, Stylo/Taffy/Parley/Vello | Linux ABI, glibc, dlopen, CPU renderer | no | HTML/CSS, no JS/DOM APIs | **reference only**: headless Linux-ABI PPM proof, not linked or invoked by `/bin/browser` |
| **Boa** | Rust, >90% of latest ECMAScript (upstream claim) | `std`, `alloc`, many crates | native `no_std` build exists for `/disk/bin/js`; standalone | no built-in DOM | native ABI standalone runtime (3.05 MiB) and an optional engine candidate; not the browser renderer |
| **QuickJS** | C, ES2020 | libc, malloc, math/time | needs libc shims | no | **proven via Linux ABI** (2.17 MiB static `qjs`); embedded use needs a heap + libc shims |
| **Servo** | Rust browser, embeds **SpiderMonkey** (`mozjs`) | full desktop: `std`, tokio, hyper, rustls, winit, surfman, WebRender/wgpu, GStreamer, fontconfig/freetype, SQLite | no | yes, wide | Linux ABI only, and heavier than Firefox to bring up |
| **Firefox/Gecko** | C++/Rust, SpiderMonkey + full Web APIs | the whole Linux desktop stack | no | yes, reference quality | Linux ABI, long-term target |

## Boa

* Pure Rust, crate `boa_engine` 0.21.x, claims >90% of the latest ECMAScript.
* `Cargo.toml` has no `no_std` feature; it uses `indexmap`/`rustc-hash` with
  `std`, `dashmap`, `async-channel`, `time`, `rand`, and optional ICU4X
  `temporal`/`intl` features. A native build needs those replaced or gated.
* No JIT and no DOM/Web APIs by default. `boa_runtime` provides some host APIs
  but is still `std`.
* Best use: a native FerrumOS `js` runtime after a `no_std + alloc` port, and
  the language core for a DOM layer we own.
* **Measured on FerrumOS:** Boa 0.21.1, static glibc, **4,117,152 bytes
  (3.93 MiB)**, runs through `linux /disk/bin/boa-js`. It prints
  `BOA-ES2024-OK` with 14 required checks covering class fields/private
  fields/static blocks, arrows, templates, destructuring, spread, optional
  chaining, logical assignment, `Array.at`, `Object.hasOwn`, Map/Set, BigInt,
  RegExp named groups, JSON, generators, async/await, `Promise.all/any/
  allSettled`, async generators and `for await`. It also passes
  `Object.groupBy`, `Map.groupBy`, `Promise.withResolvers`,
  `String.isWellFormed` and RegExp `v`; this minimal build omits
  `toSorted`/`toReversed`, `ArrayBuffer.transfer` and `structuredClone`.
  `python3 tests/javascript/boa_test.py` re-runs host + FerrumOS and exits 0.
* Boa has **no `no_std` support** (`cargo check --target x86_64-unknown-none`
  fails at `std`; 153 `boa_engine` source files mention `std`). It cannot be
  linked into the in-tree browser without a full std port; it works only as a
  Linux task today.

## QuickJS

* C, ES2020, small (~1.5–3 MiB static), designed for embedding.
* Needs `malloc/free`, `memcpy/memset`, math, time and `setjmp`/`longjmp`
  shims in a freestanding build.
* Best use: the smaller embedding candidate for the in-tree browser once a
  userland heap and libc shims exist; or the fastest Linux ABI proof of a real
  engine.
* **Measured on FerrumOS:** QuickJS 2024-01-13, static glibc, **2,272,856
  bytes (2.17 MiB)**, runs through `linux /disk/bin/qjs /disk/modern.js` and
  prints `QJS-ES2020-OK` after classes, arrow functions, template literals,
  destructuring, spread, `Map`/`Set`, a 16 MiB typed array, BigInt, RegExp,
  JSON, optional chaining, generators and promise microtasks. `-e 'print(1+2)'`
  prints `3`; both tasks exit 0. Test: `python3 tests/javascript/qjs_test.py`.
  It is **not** embedded in the in-tree browser yet.

## Servo

Servo 0.8.0 is a browser engine, not a JavaScript library. Its workspace
declares:

```toml
js = { package = "mozjs", version = "=0.27.0", features = ["intl", "libz-sys"] }
tokio = "1"
hyper = "1.10"
rustls = "0.23"
winit = "0.30.13"
surfman = "0.14.0"
webrender = "0.70.1"
wgpu-core = "30"
gstreamer = "0.25"
fontconfig_sys = "6"
freetype-sys = "0.23"
rusqlite = "0.38"
```

Consequences:

* **It does not solve the native `no_std` problem.** Servo is a `std` desktop
  workspace built with `./mach bootstrap` / `./mach build`, targeting
  Linux/macOS/Windows/Android/OpenHarmony. It cannot link into `/bin/browser`.
* **Its JS engine is SpiderMonkey**, so a Servo port is a full Linux-ABI
  project, not an alternative to Boa/QuickJS for the native browser.
* It expects windowing, OpenGL/WebGL, fonts, TLS, an event loop, threads and a
  large writable profile. That is the same class of blockers as Firefox, with
  a younger embedding API and a very heavy build.
* **Its components are useful even if Servo itself is not:**
  * `html5ever` / `markup5ever` — spec-compliant HTML parsing (std/alloc).
  * `cssparser`, `selectors`, Stylo — CSS parsing and selector matching.
  * `taffy` — layout (has a `std` feature).
  * `url`, `encoding_rs`, `unicode-*`, `tendril` — text/URL utilities.
  * `webrender` / `vello_cpu` — rendering, but with GL/CPU backends and heavy
    dependencies.

## Native engine M1 status

The shipping browser's engine is now a heap-backed native DOM with a forgiving
HTML tree builder, the CSS selector/cascade engine and a from-scratch JS
interpreter (closures, prototypes/new/this, ES6 classes without
extends/super, objects/arrays/strings, exceptions, events, timers).  It
executes inline scripts, mutates the live DOM and relayouts/paints;
`getComputedStyle()` exposes the supported CSSOM subset.
`make test-browser-native` injects `tests/browser/native/engine.html` into
FerrumFS and proves DOM, malformed HTML, cascade/box/flex and script/event/
timer behaviour on serial markers and framebuffer pixels.  It does **not** run
Firefox/SpiderMonkey, Blitz, WebKit or a Linux subprocess, and it has no
eval/JIT/WebAssembly.  See `docs/BROWSER_NATIVE_ENGINE.md` for the full support
matrix and gaps.

## Native-only rule

The shipping browser and its engine must remain freestanding native ABI:

* no `PT_INTERP`, glibc, `dlopen`, Linux `syscall`, Blitz, GTK, WebKit, X11 or
  Wayland client in `/bin/browser`;
* DOM, HTML parsing, CSS cascade/layout/paint and script execution stay in
  Rust under `user/browser/` and use `int 0x80`/native userlib only;
* HTTPS may use the vendored `no_std` rustls stack, which is native code;
* an external engine may be used only after a native-ABI port and explicit
  integration tests; a Linux-ABI subprocess is not a browser engine.

## Recommendation

1. **Native in-tree browser:** extend the shipped DOM/CSS/JS engine. The
   nativebrowser stream owns `dom.rs`, `html.rs`, `css.rs`, `layout.rs`,
   `js.rs`, events and tests. Boa's no_std runtime (`/disk/bin/js`) is the
   strongest standalone ES2024 candidate if the own engine cannot reach the
   required JS semantics; QuickJS is Linux-ABI-only unless ported. Reuse
   Servo's `html5ever`/`cssparser` only after a `no_std + alloc` port.
2. **Blitz:** keep as a pinned, headless, Linux-ABI reference renderer for
   pixel/layout comparison. It must not become the shipping browser or a
   hidden backend.
3. **Full modern-browser parity:** Firefox/Gecko remains the primary external
   target. Servo is a secondary Linux-ABI research path, not a shortcut around
   the missing syscalls, display server and GPU stack.
4. **Do not claim “modern browser JavaScript”** until the native DOM, event
   loop, timers, fetch/storage and a real engine all pass their own tests on
   FerrumOS.

## Evidence sources

* Boa README and `core/engine/Cargo.toml`:
  <https://github.com/boa-dev/boa>
* QuickJS: <https://bellard.org/quickjs/>
* Servo README and workspace `Cargo.toml`:
  <https://github.com/servo/servo>
* Firefox feasibility measurements: `compat/docs/FIREFOX_FEASIBILITY.md`
* Current FerrumOS Linux ABI evidence: `docs/LINUX_ABI.md`
