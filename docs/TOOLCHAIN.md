# FerrumOS native C/C++/Rust SDK (M1)

`tools/ferrum-sdk/` turns C, C++ and Rust source files into **static
native-ABI FerrumOS executables**.  Every program it produces is:

* an `ET_EXEC` at `0x0000_0100_0040_0000` (`USER_BASE + 4 MiB`);
* exactly two `PT_LOAD` segments — R+X text/rodata, R+W data/bss — plus an
  optional `PT_TLS` when the program has thread-local variables;
* free of `PT_INTERP`, `PT_DYNAMIC`, `DT_NEEDED`, undefined symbols and
  relocations;
* compiled against a syscall layer that issues the **native** ABI v2 numbers
  from `kernel/src/syscall.rs` (`syscall` with `rax` = native number), never a
  Linux number.

The default drivers run on the host and cross-compile.  **The host is not the
target**: nothing from the host's libc, crt, dynamic loader or `std` is linked
into the output.  A compiler also runs **inside FerrumOS**: TinyCC is built for
the native ABI and staged at `/disk/bin/tcc` with its own guest sysroot, so a
user can boot the image and compile a C program from the guest shell with no
host toolchain in the path.  See "In-guest compiler" below.  The host drivers
remain the default because the guest compiler is C-only and does not replace
the C++/Rust drivers.

```sh
make sdk                     # build the sysroot + archives  (tools/ferrum-sdk/sysroot)

tools/ferrum-sdk/ferrum-cc    hello.c  -o hello
tools/ferrum-sdk/ferrum-c++   app.cpp  -o app
tools/ferrum-sdk/ferrum-rustc app.rs   -o app
```

Each driver links `crt0`, the appropriate runtime archive, and validates the
result with `elfguard.py` and `user/validate.sh --mode static` before it exits.
A failed guard is a non-zero exit, not a warning.

**Status:** The default subset is implemented and tested on BIOS and UEFI
under QEMU TCG.  The **full runtime** (musl for ISO C11/POSIX and
libc++/libc++abi/libunwind for C++17 with exceptions and RTTI) and the
**in-guest TinyCC compiler** are opt-in targets: `make sdk-musl`,
`make sdk-tcc`, `make test-sdk-cc`, `make test-sdk-full`.  Rust `std` is still
not available (the target has no `std` platform layer).

## Host requirements

| Tool | Version used for the evidence | Role |
|---|---|---|
| `clang` / `clang++` | Ubuntu clang 18.1.3 | compiler, `lld` driver, freestanding headers |
| `ld.lld` | Ubuntu LLD 18.1.3 | linker |
| `rustc` + `cargo` | rustc 1.100.0 | Rust programs and the `core`/`alloc` sysroot |
| `rust-src` component | 1.100.0 | required: the custom target has no prebuilt `core` |
| compiler-rt builtins | `llvm-18/lib/clang/18/lib/linux/libclang_rt.builtins-x86_64.a` | `__udivti3`, `__multi3`, … |
| `binutils` | GNU 2.42 | `readelf`/`nm` used by the guard |

Override with `FERRUM_CC`, `FERRUM_CXX`, `FERRUM_RUSTC`, `FERRUM_CARGO`,
`FERRUM_AR`, `FERRUM_SYSROOT`.  `ferrum-rustc --print-config` prints every
resolved path.

Licensing: the SDK itself is MIT (repository `LICENSE`).  The only third-party
code linked into a produced program is LLVM's compiler-rt builtins archive
(`libclang_rt.builtins-x86_64.a`, Apache-2.0 WITH LLVM-exception) for 128-bit
integer division and similar helpers, and — for Rust — `core`, `alloc` and
`compiler_builtins` from the installed Rust toolchain (MIT/Apache-2.0).  No
GPL code is linked, no host glibc or libstdc++ is used, and the SDK does not
vendor a compiler.

## Layout

```
tools/ferrum-sdk/
  ferrum-cc, ferrum-c++           C and C++ drivers (thin edit of ferrum-cc.py)
  ferrum-rustc                    Rust driver
  ferrum-cc.py                    shared C/C++ driver implementation
  ferrum-rustc.py                 Rust driver implementation
  elfguard.py                     ELF/ABI + native-syscall guard
  build-libs.sh                   build libferrumc.a / libferrumcxx.a
  install.sh                      assemble sysroot/ (headers, archives, ld scripts)
  lib/ferrum.ld                   static ET_EXEC linker script (no TLS)
  lib/ferrum-tls.ld               same, plus PT_TLS
  lib/crt0.S                      _start / __ferrum_start
  lib/include/                    SDK headers (C + <ferrum/abi.h> + <new>)
  lib/src/                        SDK runtime sources
  rust/x86_64-ferrum.json         Rust target spec
  rust/ferrum/                    the `ferrum` crate (no_std + alloc)
  samples/                        hello.c fileio.c alloc.c tls.c cxx.cpp
                                  rust.rs rust-tls.rs
tests/sdk/abitest.c               internal conformance probe (printf, errno,
                                  mmap, alloc, clocks, argc/argv)
tests/sdk/alloctest.c             allocator stress: aligned_alloc 16..4096,
                                  realloc shrink/grow, small-block reuse
tests/sdk/badabi.c                negative control: Linux syscall number must
                                  return ENOSYS on a native task
tests/sdk/negative_test.py        guards a set of deliberately malformed ELFs
tests/sdk/sdk_test.py             host gate            (`make test-sdk`)
tests/sdk/sdk_guest.py            BIOS+UEFI guest gate (`make test-sdk-guest`)
```

`sysroot/` and `build/` under `tools/ferrum-sdk/` are generated and ignored.

## Entry contract

`user/userlib.rs` and `docs/SYSCALL_ABI.md` define the native entry state:

* `RDI` = `argc`, `RSI` = `&argv[0]`;
* `RSP` points at `[argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv…]`.

`lib/crt0.S` re-reads `argc`/`argv` from `RSP` (the stack copy is
authoritative, the registers are a hint), derives `envp` as
`argv + argc + 1`, aligns the stack to 16 bytes and calls
`__ferrum_crt_enter(argc, argv, envp)`.

`__ferrum_crt_enter` (in `lib/src/crt.c`) then:

1. publishes `environ`, `ferrum_sdk_argc`, `ferrum_sdk_argv`;
2. registers the `.fini_array` runner on the exit table *first*, so it runs
   last (LIFO);
3. runs `.preinit_array`, then `.init_array` in order;
4. calls `main(argc, argv, envp)`;
5. `exit(code)`.

`exit()` runs the exit table in reverse registration order and then issues
native `SYS_EXIT`.  The table is bounded at 64 entries; overflow makes
`atexit`/`__cxa_atexit` return non-zero rather than silently dropping a
destructor.  `__cxa_finalize(NULL)` runs the whole table;
`__cxa_finalize(handle)` runs only the entries registered for that handle.

C++ programs may write an ordinary `int main()`.  A freestanding clang C++
compile does not give `main` C linkage, so the driver detects
`_Z4mainv` / `_Z4mainiPPc` / `_Z4mainiPPcS0_` in the objects and passes
`-Wl,--defsym=main=<mangled>`.  `extern "C" int main(...)` also works and
needs no alias.

## Linker script

`lib/ferrum.ld` is `user/user.ld` plus the startup-array sections, with the RW
segment forced onto a page boundary:

| Section | Segment | Notes |
|---|---|---|
| `.text` (starts with `.text.start`) | `text` R+X | `ENTRY(_start)` must be the first byte |
| `.rodata`, `.data.rel.ro` | `text` | no read-only LOAD exists in the native contract |
| `.preinit_array` | `data` | `KEEP`, so `--gc-sections` cannot drop constructors |
| `.init_array`, `SORT_BY_INIT_PRIORITY` | `data` | C++ globals and `__attribute__((constructor))` |
| `.fini_array`, `SORT_BY_INIT_PRIORITY` | `data` | C++ globals' destructors via `__cxa_atexit` |
| `.data`, `.got` | `data` R+W | a `BYTE(0)` keeps the segment non-empty |
| `.bss`, `COMMON` | `data` | zero-filled by the loader |
| `.tdata`, `.tbss` | `tls` `PT_TLS` | only in `ferrum-tls.ld` |
| `eh_frame`, `dynamic`, `dynsym`, `hash`, `rela`, `interp`, notes | discarded | rejected by design |

`ferrum.ld` emits **no** `PT_TLS` at all; `ferrum-tls.ld` is selected
automatically when an input object defines `.tdata`/`.tbss`.  Emitting an empty
`PT_TLS` for every program would be harmless for the kernel but would make the
ELF less honest about which programs use TLS.

## C library subset (`libferrumc.a`)

Every call below reaches the native kernel table directly — there is no
`errno`-preserving libc underneath.

| Area | Provided |
|---|---|
| process | `exit`, `_exit`, `abort`, `atexit`, `__cxa_atexit`, `__cxa_finalize`, `getpid`, `getppid`, `sleep`, `sleep_ms`, `usleep`, `sethostname`-free |
| file I/O | `open`, `creat`, `close`, `read`, `write`, `lseek`, `fstat`, `stat`, `lstat`, `truncate`, `ftruncate`, `unlink`, `rmdir`, `mkdir`, `rename`, `chmod`, `dup2`, `pipe` |
| extended stat | `stat_meta` → `SYS_STAT_META` (mode/uid/gid/nlink/times) |
| memory | `mmap`, `munmap`, `sbrk`, `malloc`, `calloc`, `realloc`, `free`, `aligned_alloc`, `memalign`, `posix_memalign` |
| formatted output | `printf`, `fprintf`, `dprintf`, `snprintf`, `vsnprintf`, `sprintf`, `asprintf`, `puts`, `putchar`, `fputs`, `fputc` |
| string/memory | `memcpy`, `memmove`, `memset`, `memcmp`, `memchr`, `strlen`, `strnlen`, `strcmp`, `strncmp`, `strcpy`, `strncpy`, `strcat`, `strncat`, `strchr`, `strrchr`, `strstr`, `strdup`, `strndup` |
| conversion | `strtol`, `strtoul`, `strtoll`, `strtoull`, `atoi`, `atol`, `abs`, `labs`, `llabs` |
| ctype (ASCII) | `isalpha`, `isdigit`, `isalnum`, `isspace`, `isupper`, `islower`, `isprint`, `ispunct`, `isxdigit`, `tolower`, `toupper` |
| process/system | `spawn`, `wait_pid`, `kill`, `uptime_ms`, `clock_gettime_ns`, `getrandom`, `uname_text`, `getenv` |
| stdio objects | `stdin`/`stdout`/`stderr`, `fdopen`, `fopen`, `fclose`, `fread`, `fwrite`, `fflush` |

`printf` conversions: `%d %i %u %x %X %o %p %c %s %%` with `h`/`l`/`ll`/`z`/`t`
length modifiers, and the `- 0 + space #` flags, width, and precision
(including `*`).  **There is no floating-point conversion** — `%f`, `%e`,
`%g` and `%a` print literally as `%f` etc. so a caller sees the gap instead of
reading garbage.  There is no `scanf`.

### One errno wart you must know about

The shared VFS layer returns Linux-style codes, and its "not found" value is
**-2**.  Native `ENOMEM` is also -2, while native `ENOENT` is -3.  `stat()`
on a missing path therefore returns `ENOENT` while `open()`, `unlink()`,
`rmdir()`, `mkdir()`, `rename()` and `chmod()` return the -2 spelling.  The
SDK does not rewrite kernel returns (that would hide a real ABI question), so
`errno.h` provides `ferrum_errno_is_missing(errno)`, which accepts both.  The
in-tree userland has the same workaround (`user/programs/cp.rs`,
`find.rs`, `mkdir.rs`, `edit.rs` all test both).  Fixing it means changing the
native ABI, which this milestone deliberately does not do.

`mmap` protects with the **native** encoding, which differs from POSIX: bit 0
means writable and bit 1 means executable (`kernel/src/syscall.rs`
`sys_mmap_inner`).  The SDK header states this; callers that pass `0` get a
writable mapping and callers that pass `1` also get writable; `2` is
executable.  There is no read-only anonymous mapping in the native ABI.

The allocator (`lib/src/malloc.c`) serves requests ≤ 1024 bytes from 64 KiB
native `mmap` slabs in 16-byte size classes with per-class free lists, and
larger requests as one `mmap` each with a header, released on `free`.  It is
**single-threaded**; there is no lock.  `free` on an unknown pointer aborts
instead of corrupting an unrelated mapping.

## C++ runtime subset (`libferrumcxx.a`)

Compiled with `-fno-exceptions -fno-rtti -fno-threadsafe-statics`.

| Provided | Notes |
|---|---|
| `operator new` / `new[]` | `malloc`; aborts on failure (no exceptions) |
| `operator new(..., nothrow)` | returns null on failure |
| aligned `operator new`/`new[]` (`std::align_val_t`) | `aligned_alloc`; nothrow variants too |
| all `operator delete` forms | sized, nothrow, aligned, array — all `free` |
| placement new/delete | inline in `<new>` |
| `__cxa_atexit`, `__cxa_finalize` | bounded 64-entry LIFO table in `crt.c` |
| `__cxa_guard_acquire/release/abort` | single-threaded guard handshake |
| `__cxa_pure_virtual`, `__cxa_deleted_virtual` | message to fd 2, `SYS_EXIT(127)` |
| `__dso_handle` | one dummy symbol; static programs have no DSOs |
| `std::nothrow` | one definition |

Also implemented and proven by `samples/cxx.cpp`: virtual dispatch through
vtables, global and function-local statics, `.init_array` ordering against
`__attribute__((constructor))`, and destructor ordering
(`atexit` → `__cxa_atexit` → `.fini_array`).

There is **no libstdc++ and no libc++**: no `<iostream>`, `<string>`,
`<vector>`, `<algorithm>`, no `std::` containers, no `std::string`.  The SDK
ships only `<new>` from the C++ standard library.

## Rust subset

`rust/x86_64-ferrum.json` sets `panic-strategy: abort`, `disable-redzone:
true`, `position-independent-executables: false`, `code-model: large`,
`+sse2` (no soft float) and `relro-level: off`.

Because a custom target has no prebuilt `core`, `ferrum-rustc` builds
`core` + `alloc` + `compiler_builtins` from the installed `rust-src` with
`cargo -Z build-std` and caches them in
`tools/ferrum-sdk/build/rust-sysroot`.  This needs `RUSTC_BOOTSTRAP=1` and
`-Zunstable-options`; the driver sets both and prints the rustc version it
used.  The first run takes ~25 s, later runs reuse the cache
(`--rebuild-sysroot` forces a rebuild).

The `ferrum` crate (`rust/ferrum`) is `#![no_std]` + `extern crate alloc`:

| Module | Surface |
|---|---|
| `abi` (`sys`) | every native syscall number, wire structs (`FsStat`, `FsMeta`, `Dirent`, `Timespec`), raw `syscall0..4` |
| `io` | `print!`, `println!`, `eprint!`, `eprintln!`, `write_all`, `read`, `write` (unbuffered) |
| `fs` | `open`, `close`, `lseek`, `fstat`, `stat`, `stat_meta`, `read_file`, `read_file_limit`, `write_file`, `mkdir`, `rmdir`, `unlink`, `rename`, `chmod`, `read_dir` |
| `process` | `pid`, `ppid`, `sched_yield`, `sleep_ms`, `uptime_ms`, `clock_ns`, `realtime_secs`, `random`, `uname`, `spawn`, `wait`, `kill`, `args` |
| `time` | `Instant`, `sleep_until`, re-exported clocks |
| `sync` | `Mutex` that never blocks (single-threaded; documented as such) |
| `alloc_shim` | `#[global_allocator]` → C `malloc`/`free`, `#[panic_handler]` → fd 2 + exit 101 |

Rust thread-locals: a `#[thread_local]` static works and the driver notices
the `.tdata`/`.tbss` in the Rust object, emitting `PT_TLS` just as it does for
C.  `#[thread_local]` is still an unstable attribute on stable rustc, so a
Rust program that uses it compiles only because `ferrum-rustc` sets
`RUSTC_BOOTSTRAP=1` (which it already needs for the custom target and
`build-std`).  `samples/rust-tls.rs` proves the path; a Rust program with no
thread-locals emits no `PT_TLS`.

`main` is `#[no_mangle] pub extern "C" fn main() -> i32`, so a Rust program
shares the C `crt0`, exit table and heap with C and C++ code in the same
image.  `ferrum::ferrum_entry!` publishes a `-> ()` main.

There is **no `std`**: no threads, no `TcpStream`, no `std::fs::File`, no
`std::process::Command`, no async runtime, no `f64` formatting (there is no
float formatter in the SDK).  `extern crate std` is a guard failure.

## The ELF/ABI guard

`elfguard.py` enforces, per file:

1. **Header** — ELF64 little-endian, `ET_EXEC`, x86-64, `e_entry ==
   0x10000400000`.
2. **Segments** — exactly two `PT_LOAD`s: the first R+X at the image base, the
   second R+W; both page aligned in offset and vaddr; no W+X; no
   `PT_INTERP`, no `PT_DYNAMIC`; no dynamic section or `DT_NEEDED`.
3. **Symbols** — no undefined symbols and no relocation sections.
4. **Marker** (`--scan`) — the `FERRUMOS-NATIVE-ABI-V2` string from the SDK's
   `syscall.S` must be present, so a link that somehow lost the SDK syscall
   layer is caught.
5. **Syscall sites** (`--scan`) — every `syscall` instruction in the
   executable segment must lie inside a `ferrum_syscall*` stub, and no
   immediate above 105 may be loaded into RAX before one (the native table is
   0..=105; 231/257/318/… are Linux-only).  Numbers ≤ 105 are covered by the
   structural check because the two tables overlap (`SYS_GETPID` is 3, Linux
   `close` is also 3).
6. **Repository contract** — `user/validate.sh --mode static` must also pass.

`tests/sdk/sdk_test.py` additionally cross-checks 32 SDK syscall numbers
against `kernel/src/syscall.rs` and `rust/ferrum/src/abi.rs`, and greps the
SDK sources and binaries for `int $0x80`, `ld-linux`, `libc.so` and `std`
runtime symbols.

## Native syscall evidence

The guest gate (`make test-sdk-guest`) runs each sample from `/disk/bin` on
both firmware targets and requires the sample's own markers plus the shell's
`run: pid N exited (0)` line.  A sample only prints its `OK` marker after its
own checks pass, and the checks fail if a syscall returns an error.

Host-side evidence per program: `elfguard.py --scan` reports the number of
`syscall` sites inside the SDK stubs, and `readelf -h -l -S` shows the static
two-segment layout (see the report in the commit message).

## Threads, TLS and signals

* **Static TLS works** for C, C++ and Rust: `PT_TLS` is emitted only when the
  program has thread-locals, the kernel allocates the block at
  `USER_TLS_BASE` and installs a variant-II thread pointer.  `samples/tls.c`
  and `samples/rust-tls.rs` prove `.tdata`, `.tbss`, address identity and
  write-back.
* **The kernel TLS mapping was fixed in this milestone.** `map_tls` used to
  map only the data pages and leave the thread-pointer page itself unmapped;
  the in-tree Rust runtime never noticed because it emits
  `fs:[sym@TPOFF]`, but clang's large code model emits `mov %fs:0, %reg`
  followed by a negative offset, which faulted with `CR2 == TP`.  The page is
  now mapped (zeroed, RW+NX).
* **`#[thread_local]` in Rust needs `RUSTC_BOOTSTRAP`.**  It is an unstable
  attribute; the driver already sets the variable for the custom target, so
  it works, but it is not a stable-Rust feature and the SDK does not claim it
  is.
* **Threads: subset no, full runtime yes.** The default `libferrumc.a` has no
  `pthread_create` and `sync::Mutex` is a single-threaded no-op.  The musl
  runtime (`make sdk-musl`) does have pthreads: `pthread_create` over
  `SYS_THREAD_CREATE`, `SYS_futex` translated to native `SYS_FUTEX` (92) for
  mutexes, condition variables and joins, and C++ `std::thread`,
  `std::mutex`, `std::lock_guard`, `std::unique_lock`,
  `std::condition_variable` and `std::atomic` on top.  Guest-measured: four
  pthreads with a shared mutex and 4000 atomic increments, and a C++
  condition-variable predicate.  Rust `std::thread` remains unavailable with
  `std`.
* **No signals from the SDK.** `SYS_SIGACTION` exists in the kernel; neither
  the subset nor the full runtime exposes a C signal API.  A C++ program that
  needs a destructor to run must return from `main`, not rely on a signal
  handler.
* **Exceptions and RTTI: subset no, libc++ yes.** The default
  `libferrumcxx.a` is built `-fno-exceptions -fno-rtti`.  The full runtime
  (`make sdk-musl`) builds libc++/libc++abi/libunwind with exceptions and
  RTTI: five nested frames unwind with destructors, a typed catch,
  `typeid`/`dynamic_cast`, `std::vector/string/map`, `std::function` and
  `std::sort` run.  libunwind is built `-D_LIBUNWIND_IS_BAREMETAL` because a
  static native ET_EXEC has no `AT_PHDR` for its `dl_iterate_phdr` path; the
  FDE table is registered from a constructor after the thread pointer exists.

## Known limits and non-claims

These are deliberate M1 boundaries, not oversights:

* The **default** subset has no full ISO C library and no libc++; those are
  available through the opt-in full runtime (`make sdk-musl`).  Rust `std` is
  not available in either.
* No dynamic linking, no shared objects, no `PT_INTERP`, no `dlopen`.
* The in-guest compiler is **C only** (TinyCC).  There is no in-guest C++ or
  Rust compiler.
* The default subset has no floating-point `printf`, no `scanf`, no locale, no
  timezone database, no `qsort`/`bsearch`; the musl runtime supplies the C
  library versions.
* The default subset has no threads; the musl runtime has pthreads and C++
  `std::thread`.  There is no TLS in DSOs (there are no DSOs).
* No package-repository integration: `make sdk` writes a local sysroot only.
* No physical-hardware validation: all guest evidence is QEMU TCG, BIOS and
  UEFI.
* The SDK headers are a compatibility surface for the native ABI, not a
  promise that any particular POSIX program compiles.

## In-guest compiler

`make sdk-tcc` builds **TinyCC 0.9.28rc** (upstream `772dc70`, vendored
unmodified at `third_party/tinycc`, LGPL-2.1-or-later) for the native ABI
against the musl port, and stages it at `/disk/bin/tcc` together with a guest
sysroot (`/disk/sdkcc`: musl crt0, crti/crtn, `libc.a`, headers and
`libtcc1.a`).  The binary is static, 523,032 bytes, ET_EXEC at
`0x10000400000`, with no interpreter and no Linux ABI.

From the guest shell:

```sh
run /disk/bin/tcc /disk/sdkcc/hello.c -o /disk/sdkcc/hello
run /disk/sdkcc/hello
```

Two target edits are applied to a scratch copy so the vendored tree stays
pristine: `ELF_START_ADDR` changes from `0x400000` to `0x10000400000` in
`x86_64-link.c`, and `tcc_new()` defaults to static linking in `libtcc.c`.
Native `open(O_CREAT)` with an execute bit follows up with `SYS_CHMOD` because
the native open call carries no mode, so a compiler's output is executable.

`make test-sdk-cc` boots BIOS and UEFI and proves three compile-and-run cases,
`-c` compilation and a two-file link, all executed inside the guest.  The
compiler is C only; it cannot compile C++ or Rust, and it does not replace the
host drivers for those.

## Full in-guest toolchain (Linux ABI)

The SDK above targets the **native** ABI.  A separate, opt-in toolchain runs
real GCC-class compilers and language runtimes **inside FerrumOS through the
Linux ABI**, with no host compiler or host libc at run time:

| Component | Version | Guest path |
|---|---|---|
| Clang / LLVM / lld | 18.1.3 (Ubuntu 24.04, glibc 2.39) | `/disk/tc/bin`, `/disk/tc/lib/clang/18` |
| glibc + libstdc++ 13 sysroot | glibc 2.39, GCC 13.3.0 | `/disk/tc/sysroot` |
| CPython | 3.12.3 | `/disk/tc/python` |
| Node.js (Ubuntu `libnode` split) | 18.19.1 | `/disk/tc/node` |
| rustc + `x86_64-unknown-linux-gnu` std | 1.100.0 | `/disk/tc/rust` |

The full toolchain volume is ~1.4 GiB apparent / ~982 MiB of data.  The
largest pieces are LLVM's `libLLVM` (118 MiB), `libclang-cpp` (62 MiB), the
Rust driver (157 MiB), Rust's LLVM (199 MiB) and the Rust std rlibs/rmeta
(161 MiB).  They are shared libraries loaded at high addresses, so the 4..16
MiB Linux main-image window only has to hold the small driver executables.

### Why the Linux ABI, not a native port

The native ABI requires a static `ET_EXEC` at `0x10000400000` with no
interpreter.  A static Clang/`cc1` has >30 MiB of text and cannot fit the
16 MiB Linux/native image window; the Linux ABI can map the code in
`libLLVM`/`libclang-cpp` above 4 GiB and run the tiny driver below 16 MiB.
The guest binaries produced by this toolchain are ordinary dynamic Linux
ELF; they run on FerrumOS through the same ABI.  This is not a native-ABI
compiler and does not replace the TinyCC/native SDK path.

### Image layout and guest commands

The memory-friendly layout is three volumes:

* a 256 MiB BIOS boot image with the kernel and ESP but **no data
  partition** (`build/toolchain-boot.img`);
* the toolchain FFS2 (`build/toolchain-ffs2.img`), attached as the second
  AHCI disk and mounted at `/disk`;
* a 16 MiB FFS2 (`build/toolchain-node.img`) with the five builtin JS files
  Ubuntu's `libnode` externalizes, mounted read-only at `/usr`.

From the guest shell:

```sh
mount ffs2 ahci1:0 /disk
mount ffs2 ahci2:0 /usr ro

linux /disk/bin/dash /disk/tc/wrap/clang --version
linux /disk/bin/dash /disk/tc/wrap/clang -O2 -o /disk/tc/out/hello /disk/tc/src/hello.c
linux /disk/tc/out/hello

linux /disk/bin/dash /disk/tc/wrap/clang++ -std=c++17 -O2 \
    -o /disk/tc/out/cxx17 /disk/tc/src/cxx17.cpp
linux /disk/tc/out/cxx17

linux /disk/bin/dash /disk/tc/wrap/clang -O1 -emit-llvm -c \
    -o /disk/tc/out/llvm.bc /disk/tc/src/llvm.c
linux /disk/tc/bin/opt -O2 /disk/tc/out/llvm.bc -o /disk/tc/out/llvm.opt.bc
linux /disk/tc/bin/llc -relocation-model=pic -filetype=obj \
    /disk/tc/out/llvm.opt.bc -o /disk/tc/out/llvm.o
linux /disk/bin/dash /disk/tc/wrap/clang -o /disk/tc/out/llvm /disk/tc/out/llvm.o
linux /disk/tc/out/llvm

linux /disk/bin/dash /disk/tc/wrap/python3 /disk/tc/src/hello.py
linux /disk/bin/dash /disk/tc/wrap/node /disk/tc/src/hello.js
linux /disk/bin/dash /disk/tc/wrap/rustc --edition=2021 -O \
    -o /disk/tc/out/rusthello /disk/tc/src/hello.rs
linux /disk/tc/out/rusthello
```

The wrappers are `#!/disk/bin/dash` scripts because the kernel's `linux`
shell command takes an ELF image directly; run them through `/disk/bin/dash`.
They add the sysroot, C++ include directories, `ld.lld` and, for rustc, a
`cc` wrapper.  Every runtime library is in the guest's default
`LD_LIBRARY_PATH` (`/disk/lib`); the glibc loader is at
`/disk/lib64/ld-linux-x86-64.so.2`, which the kernel maps from an ELF
`PT_INTERP` of `/lib64/ld-linux-x86-64.so.2`.

Build the volumes (host-side staging only) and run the gate:

```sh
make toolchain-image      # tools/toolchain/build_image.py
make test-toolchain       # tests/toolchain/guest_toolchain_test.py
```

`make test-toolchain` builds the three volumes if missing, boots the BIOS
image, mounts the toolchain and Node volumes, compiles and runs C, C++17,
LLVM IR, Python, Node and Rust, and then reads the guest-produced `.bc` and
ELF files back with `hostfs` for a host-side `llvm-dis`/`readelf` check.
Nothing on the host compiles a guest program.  Set `FERRUM_QEMU_ACCEL=kvm`
on a host with `/dev/kvm`; the same test runs under TCG otherwise.

### Packaging

`tools/toolchain/make_pkg.py` builds the v1 `.fpkg` layers that fit the
format: `ferrum-toolchain-drivers` (Clang/LLVM/lld drivers, compiler-rt
builtins, wrappers; 22 files, 8.3 MiB) and `ferrum-toolchain-meta`
(toolchain manifest, licenses, check script; 15 files, 0.96 MiB).  The v1
wire format caps a package at **128 entries**, one entry at 8 MiB and a
payload at 32 MiB.  `libLLVM`, `libclang-cpp`, `libnode`, the Rust
driver/LLVM and the Rust std sysroot exceed the size caps, and the
glibc/libstdc++ header trees exceed the entry cap, so those layers are the
toolchain image's base content (`/disk/lib`, `/disk/tc/sysroot`,
`/disk/tc/rust`), not v1 packages.  Guest install commands and the
repository `SHA256SUMS` are written to `build/toolchain-repo/README.txt`.

### The block-AIO poll window

`mount::read_at` holds an `IrqSpinLock` across the filesystem read, so a
file-backed page fault fills a libLLVM page with interrupts masked.  Under
TCG a tight poll in that state can starve QEMU's block-AIO bottom half: the
observed stuck guest had `RFLAGS.IF=0`, CR2 inside libLLVM and a task that
had mapped the library but touched only 3 MiB of it.  `kernel/src/block.rs::
poll_yield` now opens a one-instruction `sti; hlt; cli` window once per 256
polls when the scheduler is ready, giving the PIT and QEMU's main loop a
chance to run while the caller's spinlock still protects its data (the timer
only sets `need_resched`).  The KVM gate is the shipped evidence path; a
TCG run of the full Clang load is still slow and is not claimed as fixed or
as a performance result.

### Page-cache ceiling

A rustc+lld link maps libLLVM twice (rustc and the linker child) and touches a
working set larger than the old 128 MiB page cache.  Mapped file pages cannot
be evicted because the kernel has no reverse map, so the cache filled and the
`MAP_SHARED` output fault had no clean victim; lld then died in `writeEhdr`.
The cache ceiling is now **49152 pages (192 MiB)**, still inside the 16-bit
frame-owner slot field and a 75% hash-table load.  This is a bounded fix: a
workload that pins more than 192 MiB of mapped file pages can still exhaust the
cache.  The memfs `MAP_SHARED` path is separate and only writes back files up
to 2 MiB, so guest compiler output must target FFS2 (`/disk`), which the
wrappers and gate do.

### Non-claims

* The produced binaries are **Linux ABI** dynamic ELF, not native FerrumOS
  `ET_EXEC`.  The native SDK/TinyCC path is unchanged and separate.
* This is **not GCC** and not a native LLVM port.  Clang 18.1.3 is used
  through the Linux ABI; there is no `cc1`/`cc1plus` and no libstdc++
  reimplementation.
* Rust targets `x86_64-unknown-linux-gnu`, not `x86_64-ferrum`; Rust `std`
  for the native ABI is a separate SDK workstream.
* No sanitizer runtimes, debugger/lldb, `dlopen` toolchain plugins, LTO
  plugins or `clangd` are staged.  The Clang resource directory is pruned to
  x86_64 headers and compiler-rt builtins.
* Python and Node are Ubuntu 24.04 glibc 2.39 builds.  A script/JS file and
  startup are proven; no package manager, native extension build, npm
  registry, TLS/network or full Node/Python test suite is claimed.
* Node needs the five externalized builtin files on the support volume;
  without that mount it aborts in `BuiltinLoader`.
* All guest evidence is QEMU (KVM or TCG) on x86_64; no physical-hardware
  validation.  Timings are emulator wall-clock and are recorded in the
  transcript, not presented as hardware performance.
* Licenses are the Debian/Ubuntu copyright files staged under
  `/disk/tc/licenses`: LLVM Apache-2.0 WITH LLVM-exception, glibc LGPL-2.1,
  libstdc++/libgcc GPL-3.0 WITH GCC-exception, Python PSF-2.0, Node MIT,
  rustc MIT/Apache-2.0, dash BSD-3-Clause.  The FerrumOS glue is MIT.

## Tests

| Command | What it proves |
|---|---|
| `make sdk` | builds the sysroot, both archives and `crt0` |
| `make test-sdk` | host: seven samples + two conformance probes build, pass the ELF/ABI guard and `user/validate.sh`, seven malformed images are rejected, the syscall table matches the kernel, no Linux ABI surface |
| `make test-sdk-guest` | BIOS + UEFI: hello, file I/O, malloc/printf, C TLS, C++ constructors + new/delete, Rust alloc/file/print, Rust TLS, the printf/errno/mmap/clock probe, an allocator alignment/realloc stress test, plus a Linux-syscall-number negative control that must get `ENOSYS` |
| `make sdk-musl` | builds the full runtime: musl (ISO C11/POSIX), libunwind, libc++abi and libc++ for the native ABI |
| `make sdk-tcc` | builds the in-guest TinyCC binary and the `/disk/sdkcc` guest sysroot |
| `make test-sdk-cc` | BIOS + UEFI: TinyCC runs **inside the guest** and compiles+runs three C programs, `-c` objects and a two-file link |
| `make test-sdk-full` | union: subset host/guest gates plus the in-guest compiler gate |

`tests/sdk/sdk_test.py --no-build` reuses an existing sysroot;
`tests/sdk/sdk_guest.py --mode bios` runs one firmware only.

The guest gate boots the **unmodified** kernel image: the samples are injected
into a copy of `build/ffs2.img` with `hostfs`, and `tools/mkdisk.py` +
`tests/net/fix_layout.py` build the hybrid disk around the existing loader and
kernel artifacts.

## Adding a program

```sh
tools/ferrum-sdk/ferrum-cc myprog.c -o /tmp/myprog
hostfs --image ffs.img --put /tmp/myprog /bin/myprog
```

The program runs as `/bin/myprog` in the guest and receives native
`argc`/`argv`/`envp`.  Anything it prints with `printf`/`puts`/`println!` goes
through native `SYS_WRITE`.

To use a different linker layout, pass `-C link-arg=-T<your.ld>`;
`--no-validate` skips the guard for diagnostics.  Neither is recommended: the
guard exists because a wrong layout produces an image the kernel rejects with
`ENOEXEC` at run time instead of at build time.
