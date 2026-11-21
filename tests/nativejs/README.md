# Native Boa JavaScript on FerrumOS

`/disk/bin/js` is a native ring-3 FerrumOS program linked against a vendored,
`no_std` port of **Boa 0.21.1**.  It speaks the native ABI (`int 0x80`,
`SYS_*`), has no libc, no dynamic linker, and never enters the Linux ABI.

```
run /disk/bin/js -e 'let x = 40; x + 2'
run /disk/bin/js /disk/script.js
```

The engine + runtime are too large for the embedded initrd, so they are
injected into the FerrumFS partition at `/disk/bin/js` by the Makefile.  The
native image cap is 16 MiB; the stack is 2 MiB at 30 MiB and the native mmap
arena is 32..64 MiB (`kernel/src/user.rs`).

## Layout

```
third_party/boa/       vendored Boa + no_std `std` shim (see PORTING.md)
user/js/heap.rs        first-fit/coalescing allocator over SYS_MMAP
user/js/rt.rs          _start, int 0x80 wrappers, platform hooks
user/js/host.rs        CLI, console/performance/timers/fetch/storage
user/js/dom.rs         bounded DOM tree (integer nodes)
user/js/dom.js         JS wrappers (Node/Element/Text/Document/events)
user/programs/js.rs    tiny entry point
tests/nativejs/        M0/M1/M2 scripts + QEMU driver
tests/dom/             DOM script + browser screenshot test
```

## Tests

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-nativejs     # M0/M1/M2, i440fx + ATA + e1000, TCG
make test-dom          # DOM -> HTML dump -> browser paint + PNG
```

Evidence from a passing run:

```
M0 PASS
PASS class / arrow / template / destructuring / map / set / bigint / regexp / json
M1 PASS
PASS promise_async 7
M2 PASS
PASS fetch native-fetch-ok
PASS timer true
PASS storage v42
PASS microtask
DOM PASS
[browser] url=file:///disk/dom_out.html status=file status bytes=397 title=DOM Test
screenshot build/dom-browser.png 1024x768
```

`run /disk/bin/js /disk/m1.js --heap` reports the allocator state:

```
heap: chunks=3 mapped=3145728 free=998656 used=2147072
```

## CLI

* `-e CODE`, `--eval CODE`
* `FILE`
* `--dump-dom PATH` — write `document.body.innerHTML` wrapped in a minimal
  HTML document (used by the browser bridge)
* `--heap` — print allocator stats after the event loop
* `-v`, `--version`, `-h`, `--help`

`print`, `console.log/info/warn/error/debug`, `performance.now`, `setTimeout`,
`setInterval`, `clearTimeout`, `clearInterval`, `queueMicrotask`, `fetch`,
`XMLHttpRequest`, `localStorage`, `sessionStorage`, `document`, `window`,
`navigator`, `location`, `history` are host-provided.

`fetch` is synchronous inside the native call and returns a resolved Promise;
only `http://` is implemented (plain sockets 33-36).  `https://` throws a
TLS-unsupported TypeError.  Timers live in a JS closure queue so the Boa GC
keeps callbacks alive; the Rust event loop polls `__ferrumNextDue()` and
drains promise jobs with `Context::run_jobs()`.

## Honest status

* **M0/M1/M2/M3: pass** on native FerrumOS (serial evidence above).
* **M4: partial.** The in-tree browser still executes page scripts with its
  original ES5 interpreter.  Boa creates/mutates a DOM and dumps HTML to
  FerrumFS; `make test-dom` opens that page in the browser and checks the
  layout/paint screenshot.  Live page scripting through Boa inside the
  browser and interactive DOM IPC are **not** implemented.
* `Intl`/`Temporal` are not built.  `Atomics.wait` returns immediately.
  Module file loading is disabled (bytes/`MapModuleLoader` work).
* `innerHTML` is a small parsed subset (tags, attributes, text); no table
  foster-parenting, SVG, or CSS OM.  `Canvas 2D` records op calls but paints
  nothing.
