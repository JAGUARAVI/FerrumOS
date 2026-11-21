# Browser engine options

This compares the realistic ways to get modern JavaScript and browser APIs onto
FerrumOS. It is a decision record, not a claim that any of these engines runs
today beyond the evidence linked in `docs/LINUX_ABI.md`.

## Summary

| Engine | Language / JS | Runtime needs | Native `no_std`? | DOM / Web APIs | Realistic FerrumOS path |
|---|---|---|---|---|---|
| In-tree ES5 subset | own parser, ES5 subset | fixed arenas, none | yes | hand-written page model | **shipped** in `/bin/browser` |
| **Boa** | Rust, >90% of latest ECMAScript (upstream claim) | `std`, `alloc`, many crates | no; needs a port | no built-in DOM | **proven via Linux ABI** (3.93 MiB static, ES2024); native port in progress |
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

## Recommendation

1. **Native in-tree browser:** the mega agent is attempting the Boa
   `no_std + alloc` port and a DOM/Web API layer. If Boa’s `std` dependencies
   cannot be gated cleanly, **QuickJS** is the smaller, more embeddable
   fallback (2.17 MiB vs 3.93 MiB, and its C core can be built freestanding
   with an allocator). Boa is the better *standalone* engine when ES2024
   syntax is required. Reuse Servo’s
   `html5ever`/`cssparser` only if a `no_std + alloc` port of those crates is
   tractable; otherwise keep the in-tree parsers.
2. **Full modern-browser parity:** Firefox/Gecko remains the primary target.
   Servo is a secondary Linux-ABI research path, not a shortcut around the
   missing syscalls, display server and GPU stack.
3. **Do not claim “modern browser JavaScript”** until the DOM, event loop,
   timers, fetch/storage and a real engine all pass their own tests on
   FerrumOS.

## Evidence sources

* Boa README and `core/engine/Cargo.toml`:
  <https://github.com/boa-dev/boa>
* QuickJS: <https://bellard.org/quickjs/>
* Servo README and workspace `Cargo.toml`:
  <https://github.com/servo/servo>
* Firefox feasibility measurements: `compat/docs/FIREFOX_FEASIBILITY.md`
* Current FerrumOS Linux ABI evidence: `docs/LINUX_ABI.md`
