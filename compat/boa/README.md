# Boa JavaScript engine on FerrumOS

A deliberately small, standalone [Boa](https://github.com/boa-dev/boa) runtime
(`boa_engine` 0.21.1) built as a **static, non-PIE glibc ELF** and executed by
FerrumOS's Linux x86_64 ABI.  It exists to answer two questions with evidence:

1. can Boa run as a standalone JS runtime on FerrumOS, and
2. is Boa a better embedding choice than QuickJS for the in-tree browser?

It is **not** part of the browser.  The browser still has only its no-alloc
ES5-subset interpreter.

## Layout

| path | purpose |
| --- | --- |
| `Cargo.toml` | `boa_engine` 0.21, `default-features = false`, `annex-b` only |
| `.cargo/config.toml` | static + ET_EXEC link flags (`--image-base=0x400000`, lld ICF) |
| `src/main.rs` | `-e CODE` / `FILE` / no-arg runner, native `print`, `run_jobs()` |
| `modern.js` | ES2022/ES2023/ES2024 feature probe (prints `BOA-ES2024-OK`) |
| `build.sh` | reproducible static build + FerrumFS size check |
| `../../tests/javascript/boa_test.py` | host + FerrumOS end-to-end test |

## Build

Requirements:

* stable Rust 1.100 with the `rust-src` component (`rustup component add rust-src`);
* `clang` and `ld.lld` (Ubuntu 18 works);
* static glibc (`libc.a`), normally part of the host toolchain.

```sh
cd compat/boa
./build.sh
# or:
RUSTC_BOOTSTRAP=1 cargo -Zunstable-options build --release \
  --target x86_64-unknown-linux-gnu -Z build-std=std,panic_abort
```

`RUSTC_BOOTSTRAP=1` is intentional.  On Rust 1.100 `panic = "immediate-abort"`
is a real panic strategy and `-Z build-std` needs Cargo's unstable options.  The
build is still a normal release build of this project; the kernel and the rest
of the OS are unaffected.

Result (this tree, 4 vCPU, clean dependencies + std):

```
$ file target/x86_64-unknown-linux-gnu/release/boa-js
ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked,
for GNU/Linux 3.2.0, BuildID[xxHash]=674b06da2e9b400a, stripped
$ stat -c '%s' target/x86_64-unknown-linux-gnu/release/boa-js
4117152
$ readelf -h ... | grep -E 'Type|Entry'
Type: EXEC (Executable file)
Entry point address: 0x553340
```

Build time: **5m58s** for a full rebuild that includes `std` (earlier 3m06s
with the prebuilt std).  Incremental rebuilds are seconds.

### Why `build-std` and `panic = "immediate-abort"`

The FerrumFS implementation in this tree has a **4,243,456-byte per-file
limit** (12 direct + 1024 indirect 4 KiB blocks).  A plain static Boa build is
larger and static-PIE:

| build | size | ELF | fits FerrumFS |
| --- | ---: | --- | --- |
| default `crt-static` | 5,084,672 | static-pie, base 0 | no |
| `relocation-model=static`, GNU ld | 4,718,112 | ET_EXEC, base 0x200000 | no (and wrong base) |
| `+ clang/lld, ICF` | 4,693,632 | ET_EXEC, base 0x200000 | no |
| `+ build-std`, `panic=immediate-abort`, image-base 0x400000 | **4,117,152** | ET_EXEC @ 0x400000 | **yes, 126 KiB spare** |

FerrumOS maps Linux static images only in the 4..16 MiB low window, so the
image base must be 0x400000.  Rust/LLD default to 0x200000; the project config
uses `-Wl,--image-base=0x400000`.  `panic=immediate-abort` also avoids Rust
std's startup `MAP_FIXED` stack-guard page, which the FerrumOS mmap would
reject outside its low/high arenas.

If your tree has the newer 384 MiB FerrumFS with double-indirect blocks
(256 MiB file limit), the simpler 4.7 MiB non-`build-std` binary is sufficient.

## Run

On a Linux host:

```sh
./target/x86_64-unknown-linux-gnu/release/boa-js -e '1+2'
# boa-js result: 3
./target/x86_64-unknown-linux-gnu/release/boa-js modern.js
# BOA-ES2024-OK
# required-passed=14
# optional-unsupported=Array.prototype.toSorted/toReversed,ArrayBuffer.prototype.transfer,structuredClone
# boa-js result: Promise { "ok" }
```

On FerrumOS, put the binary at `/disk/bin/boa-js` and `modern.js` at
`/disk/modern.js`, then:

```
ferrum:/# linux /disk/bin/boa-js
```

`boa-js` supports `-e CODE` and `FILE`; with **no arguments** it evaluates
`/disk/modern.js`.  The no-argument form is needed because the shell's
`linux <path>` command in this tree starts the task with `argv[0]` only; it
does not forward the rest of the command line (`kernel/src/shell.rs` calls
`linux::spawn(data, name, parent)`).  `-e` is proven on the host.  The test
also overwrites `/disk/modern.js` with `1+2` and runs the same binary a second
time to prove in-guest arithmetic evaluation.

## Test

```sh
python3 tests/javascript/boa_test.py
```

The test builds the binary, verifies it is statically linked and below the
FerrumFS limit, runs the host `-e` and `modern.js` cases, creates a temporary
16 MiB FerrumFS image, boots the BIOS image, and asserts:

* `BOA-ES2024-OK` and `required-passed=14` on the FerrumOS serial console;
* `boa-js result: 3` for the in-guest `1+2` script;
* `linux: pid N exited (0)` for both runs.

The full transcript is saved to `build/boa-js.log`.

## Language coverage (probed, not claimed from upstream)

Required checks that pass on FerrumOS:

* class fields, private fields/methods, static blocks, `super`
* arrow functions and lexical `this`, default parameters
* template literals and `String.raw`
* object/array/parameter destructuring, rest/defaults
* array/object/call spread
* optional chaining, nullish coalescing, `??=`/`||=`/`&&=`
* numeric separators, `Array.prototype.at`, `Object.hasOwn`
* `Map`/`Set`, `BigInt` (including `2n ** 64n`)
* `RegExp` named groups, `replaceAll`, case-insensitive matching
* `JSON` parse/stringify
* generators, `yield*`
* `async`/`await`, `Promise.all`/`any`/`allSettled`, microtasks, async
  generators and `for await`

ES2023/2024 extras that also pass: `Object.groupBy`, `Map.groupBy`,
`Promise.withResolvers`, `String.prototype.isWellFormed`/`toWellFormed`,
RegExp `v` flag, `findLast`, `Object.fromEntries`.

Missing in this build: `Array.prototype.toSorted`/`toReversed`,
`ArrayBuffer.prototype.transfer`, and `structuredClone`.  `structuredClone` is
a Web API supplied by `boa_runtime`, which this minimal build does not link
(size).  `Intl`/Temporal are disabled by `default-features = false`.

## Linux syscall needed

Boa's Rust/glibc startup calls `poll(2)`; the kernel previously returned
`ENOSYS`.  glibc's static `__libc_check_standard_fds` treats that as fatal and
calls `abort()`, which in FerrumOS has no signal delivery and faults on the
final `hlt`.  `kernel/src/linux.rs` now implements a minimal non-blocking
`poll`:

* validates up to 1024 `struct pollfd`s in user memory;
* fds 0..2 and used file descriptors are valid, others report `POLLNVAL`;
* valid descriptors report `POLLOUT` when requested (files/console are always
  writable), no `POLLIN` readiness queue yet;
* positive timeouts return 0 immediately (no sleeping).

`make test-linux` after the change: **PASS** (static fixture, static glibc,
dynamic ET_EXEC, PIE, high mmap) — see `build/linux-abi.log`.

## Embedding assessment

* `boa_engine` uses `std` unconditionally.  There is no `no_std` feature; the
  `src/sys` fallback re-exports `std::time`, and 153 source files in
  `boa_engine` mention `std`.  A check with `--target x86_64-unknown-none`
  fails immediately with `can't find crate for std` (also from `serde_core`,
  `rustc-hash`).  It cannot be linked into the freestanding no_std browser.
* Running Boa in a separate ring-3 Linux task is possible (that is this
  project), but the in-tree browser has no process/IPC interface to one.
* Host max RSS is ~4.0 MiB for `-e` and ~5.0 MiB for `modern.js`; the static
  image occupies 4.1 MiB on disk.  That is fine for a standalone Linux task,
  but it is large for the kernel's freestanding userland.
* `boa_runtime` 0.21.1 supplies `Console`, `StructuredClone`, `TextEncoder`/
  `TextDecoder`, `setTimeout`/`setInterval`, `URL`, and optionally blocking
  `fetch` (reqwest).  These are real Web APIs that shorten browser integration
  *if* the engine already runs in an environment with std and blocking I/O.
  They do not remove the std/no_std barrier.

## Boa vs QuickJS for FerrumOS

| | Boa 0.21.1 (this work) | QuickJS 2024-01-13 (sibling tree) |
| --- | --- | --- |
| size, static glibc | 3.93 MiB (build-std) | 2.17 MiB |
| language level proven | ES2022 syntax + many ES2023/24 builtins | ES2020 |
| build | Cargo + rust-src + clang/lld + `RUSTC_BOOTSTRAP` | C toolchain |
| clean build | ~6 min | seconds to a couple of minutes |
| runtime | Rust interpreter, ~5 MiB RSS | C interpreter, small |
| no_std / freestanding | **no** | core can be built freestanding with a custom allocator/libc shim |
| Web APIs | `boa_runtime` (std/blocking) | `js_std` optional, not browser APIs |

**Recommendation**

* **(a) Standalone JS runtime on FerrumOS:** QuickJS is the better default:
  less than half the size, a much larger safety margin under FerrumFS limits,
  and a simpler build.  Boa is the better choice only when ES2022+ syntax is
  a hard requirement; it is proven to run there, but its 4.1 MiB image leaves
  only 126 KiB under the 4.05 MiB per-file cap in this tree.
* **(b) Embedding in the in-tree browser:** QuickJS, clearly.  Boa cannot be
  built for `x86_64-unknown-none` without a std port and would need a separate
  process/IPC architecture; QuickJS's C core is designed to be embedded with
  custom allocation and no libc stdio.  Neither engine is currently embedded:
  the browser still runs its compact ES5-subset interpreter, and this work
  does not change that.

## Limitations

* `default-features = false` means no `Intl`, no Temporal, no float16/xsum.
* `panic = "immediate-abort"` means a Rust panic aborts instead of unwinding.
* The `poll` support is a readiness probe, not a blocking wait queue.
* The guest test cannot pass `-e` because this tree's shell does not forward
  argv; the binary's `-e` path is tested on the host.
