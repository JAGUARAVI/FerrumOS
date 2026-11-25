# Boa v0.21.1 → native FerrumOS (`no_std` + `alloc`)

This directory vendors **Boa v0.21.1** (engine + its six sibling crates) and
the minimal third-party set needed to build it without `std`, libc, a dynamic
linker, or a Linux ABI.  It is consumed by `user/programs/js.rs`, `make
test-dom` and the shipping in-tree `/bin/browser` through
`build/boa/libboa_engine.rlib`.

```
third_party/boa/
  Cargo.toml            workspace (std shim + seven boa crates)
  std/                  FerrumOS `std` compatibility crate (named `std`!)
  boa/boa_*             patched upstream crates
  vendor/               crates.io sources for the exact Cargo.lock versions
  build.sh              cargo build + stage rlibs into build/boa
  fix_checksum.py       recompute .cargo-checksum.json after vendor edits
  PORTING.md            this file
```

## The core trick: a crate named `std`

`x86_64-unknown-none` has no sysroot `std`, but FerrumOS user binaries are
built for `x86_64-unknown-linux-gnu` with `-nostdlib` (static ELF64, SysV ABI,
`int 0x80` syscalls).  Cargo accepts a path dependency whose **package name is
`std`**; it is passed to rustc as `--extern std=libstd-<hash>.rlib` and shadows
the sysroot standard library.  Consequently:

* Boa's `use std::...` paths need **no source rewrite**.
* The compiler injects `std::prelude::rust_{2021,2024}` from the shim into
  every module, so `String`, `Vec`, `Box`, `format!`, `println!`, `Option`
  methods etc. keep working.
* `#[global_allocator]` and `#[panic_handler]` live in the shim, so every Boa
  rlib can be compiled for a no_std target.  The allocator forwards to
  `ferrum_alloc`/`ferrum_dealloc`/`ferrum_realloc`, supplied by
  `user/js/heap.rs` at final link.
* `FloatExt` in the prelude supplies the `f64` methods that std implements via
  libm (`sqrt`, `sin`, `floor`, `powf`, `rem_euclid`, ...), backed by the
  vendored `libm` crate.

The shim is not a general std: it is exactly the surface Boa (and the engine's
direct dependencies) use on a single-BSP OS.

## What the shim provides

| std area | replacement |
|---|---|
| `core`, `alloc` modules | re-exported (`fmt`, `mem`, `ops`, `slice`, `cell`, `rc`, `string`, `vec`, `boxed`, ...) |
| `collections::{HashMap,HashSet}` | `hashbrown` with `foldhash` default hasher |
| `collections::{BTreeMap,BTreeSet,VecDeque,BinaryHeap,LinkedList}` | `alloc` |
| `hash_map::{RandomState,DefaultHasher}` | deterministic FNV-1a |
| `sync::{Mutex,Condvar,Arc,LazyLock}` | spin lock / no-op wake / `alloc::sync::Arc` / single-thread `LazyLock` |
| `thread_local!` | lazily-initialised single-thread statics (`LocalKey`) |
| `time::{Duration,Instant,SystemTime,UNIX_EPOCH}` | PIT/nanosecond platform hooks |
| `io::{Read,Write,BufReader,Bytes,Cursor,File}` | in-memory readers/writers; `File` is always `NotFound` (file loading is done by the FerrumOS host and fed to Boa as bytes) |
| `path::{Path,PathBuf,Component}` | lexical path type (no OS filesystem) |
| `fs::read*` | `Unsupported` (no fs in the engine) |
| `thread::{sleep,spawn,yield_now}` | cooperative no-ops |
| `process::{abort,exit}` | platform hooks |
| `float` methods | `libm` + `FloatExt` in the prelude |
| `println!/print!/eprintln!` | platform write hook (`SYS_WRITE` in the runtime) |

## Patches to Boa and its dependencies

Every patch is in-tree; `git diff` is not available for the vendor tree, so
this list is authoritative.

### boa_engine
* `job.rs`: `SimpleJobExecutor` is now a synchronous FIFO.  Removed
  `futures-concurrency`/`futures-lite`; async jobs (`Atomics.waitAsync`,
  Rust `JsPromise` futures) are discarded instead of blocking the only CPU.
  `run_jobs_async` is a thin wrapper over `run_jobs`.  Jobs are popped into
  a local before `call`: a live `RefMut` across a callback that queues another
  promise job caused `RefCell already borrowed` (fixed during bring-up).
* `builtins/atomics/futex.rs`: rewritten.  `Atomics.wait` validates the value
  and returns `"timed-out"` immediately; `notify` returns 0.  No Condvar,
  oneshot channel, or thread parking.
* `builtins/symbol/mod.rs`: global symbol registry uses `Mutex<hashbrown::HashMap>`
  instead of `dashmap::DashMap`.
* `builtins/math/mod.rs`: `Math.random` calls `crate::sys::random_f64()`
  (platform xorshift64* hook) instead of the `rand` crate.
* `builtins/date/utils.rs`: the `time` crate fallback parser for the
  `toString`/`toUTCString` formats is removed.  The ECMAScript
  `YYYY-MM-DDTHH:mm:ss.sssZ` parser is in-tree and still used.
* `object/builtins/jsdate.rs`: `JsDate::new_from_parse` returns a TypeError
  (the Rust-side RFC3339 helper depended on `time`).
* `context/hooks.rs`: `utc_now` uses the platform epoch hook; local timezone
  offset is fixed at 0 (UTC).
* `module/loader/mod.rs`: lexical path normalisation instead of
  `std::path::Component`; file-backed `SimpleModuleLoader` construction still
  compiles but `fs::read` is unsupported.  Use `MapModuleLoader` with bytes.
* `vm/source_info/mod.rs`: `SourcePath` stores `Rc<PathBuf>` so no
  `PathBuf → Rc<Path>` unsizing is required.
* `object/datatypes.rs`: removed the `HashMap` `JsData` impl that collided with
  the `hashbrown::HashMap` impl (they are the same type in the shim).
* `object/jsobject.rs`: added `try_downcast_mut`, the non-panicking variant
  of `downcast_mut` (uses `try_borrow_mut`).
* `builtins/map/ordered_map.rs`, `builtins/set/ordered_set.rs`: the
  `MapLock`/`SetLock` GC finalizers use `try_downcast_mut` and skip the
  unlock when the container is still borrowed.  GC can finalize a stale
  iterator lock during a live `Map`/`Set` iteration; the old finalizer
  panicked with `BorrowMutError` on the browser `test-browser` navigation
  sequence.  The only downside is retained empty slots, not an abort.
* `job.rs`/`jspromise.rs`: only `core` future/pin/task types remain; the
  public `JsFuture` polling API is kept.
* Dependencies: `indexmap` and `rustc-hash` built without `std`; `serde`
  (`derive`, `rc`, `alloc`), `serde_json` (`alloc`), `num-bigint`,
  `num-integer`, `num-traits` (`libm`), `num_enum`, `regress`
  (`backend-pikevm`, `utf16`, no `std`), `fast-float2`, `arrayvec`,
  `thin-vec`, `small_btree`, `tag_ptr` all no_std.
* Removed unused/unsupportable deps: `dashmap`, `rand`, `time`,
  `futures-*`, `icu_normalizer` is **kept** (`compiled_data`, no_std),
  `icu_properties` is kept for parser Unicode property escapes.
* Disabled features: `intl`, `intl_bundled`, `temporal`, `experimental`,
  `float16`, `xsum`, `js`, `embedded_lz4`, `deser`, `serde` AST
  serialisation, `arbitrary`, `either`, `trace`, `native-backtrace`.
  `annex-b` remains available but is not enabled by the release build.

### boa_gc
* Removed duplicate `Trace`/`Finalize` impls for `std::collections::HashMap`
  and `HashSet` (the shim aliases them to hashbrown); the hashbrown and
  HashSet impls remain.  `BOA_GC`/`GC_DROPPING` use the shim `thread_local!`.

### boa_interner
* `static_syms!` now emits `::std::sync::LazyLock` instead of
  `::once_cell::sync::Lazy`.  `once_cell` is still built (unused).

### boa_ast / boa_parser / boa_string
* No functional changes beyond no_std feature selection.  `boa_string`
  aliases `FxHashSet` to `std::collections::HashSet<_, FxBuildHasher>`.

### Vendored third-party edits
* `rustc-hash`: provides `FxHashMap`/`FxHashSet` aliases in no_std mode using
  hashbrown.
* `small_btree`: converted to `#![no_std]` + `alloc`.
* `tag_ptr`: `#![no_std]` + `core::ptr`.
* `regress`: no_std imports (`alloc::Box/String/Vec`, `core::error::Error`,
  hashbrown `HashMap`, memchr `alloc` feature).
* `fast-float2`: `core::error::Error` under no_std.
* `libm`: vendored; no build-time dependency on a system math library.
* `memchr`: `alloc` feature through regress.

## Build and reproducibility

```sh
export PATH=$HOME/.cargo/bin:$PATH
third_party/boa/build.sh
```

`Cargo.lock` pins every crate; `.cargo/config.toml` replaces crates.io with
`vendor/` and sets `net.offline = true`, so the build needs no network.
`build.sh` stages the engine rlib plus every transitive rlib/proc-macro into
`build/boa/`; `user/build.sh` links them into `/bin/js`.

## Known cuts (honest list)

* No `Intl` (ECMA-402), no `Temporal`, no `Float16Array`, no `xsum`.
* `Atomics.wait` never blocks; `Atomics.waitAsync` resolves immediately and
  Rust-side `JsFuture`s are not driven by an async runtime.
* No engine-side filesystem/module loader; the FerrumOS host reads script
  files and passes bytes.  `MapModuleLoader` supports byte-provided modules.
* Local timezone is UTC; Rust `JsDate::new_from_parse` is unavailable.
* `Date.parse` accepts the ECMAScript ISO format and an in-tree fallback, but
  not the old `time`-crate-only `toString`/RFC2822 formats.
* Boa's `std::io::Write for ThinVec<u8>` and other std-only conveniences are
  present through the shim but `File`/`fs` are stubs.
* The engine is single-threaded: one `Context` per process, one BSP.
