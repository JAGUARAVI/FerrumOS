# FerrumOS native SDK and in-guest C compiler

`tools/ferrum-sdk/` produces **static native-ABI FerrumOS executables** from C,
C++ and Rust, and it also builds a C compiler that **runs inside FerrumOS**.
Every image the SDK produces is:

* an `ET_EXEC` at `0x0000_0100_0040_0000` (`USER_BASE + 4 MiB`);
* page-aligned `PT_LOAD` segments (the in-tree subset emits exactly two,
  R+X and R+W; the full runtime's linker script emits two plus optional
  `PT_TLS`);
* free of `PT_INTERP`, `PT_DYNAMIC`, `DT_NEEDED`, undefined symbols and
  relocations;
* compiled against the **native** ABI v2 numbers from `kernel/src/syscall.rs`
  (`syscall` with `rax` = native number), never a Linux number.

The compiler runs on the host **and**, for C, in the guest.  Nothing from the
host's libc, crt, dynamic loader or `std` is linked into the output.

## Status

> **Branch status (`toolchain-full`, 2026-12-03).**  Both earlier lanes
> (`toolchain-guest`, `toolchain-merge`) are merged into `main`; this branch
> starts from that state.  It adds three capabilities and a stronger gate:
> fully static Linux-ABI deployment (`-static` C++17 with exceptions, RTTI,
> STL and `std::thread`, no `PT_INTERP`/dynamic section), a real CPython
> REPL plus `ssl`/`sqlite3`/`http.server`/`urllib` over guest loopback, and a
> Node.js timers + `http` server/client + `fs` probe.  The status rows cite
> the gate that carries each marker; a row is only a PASS where the matching
> `make` target below records one.

| Capability | State | Evidence |
|---|---|---|
| ISO C11 + POSIX.1-2008 (musl 1.2.5) | **full library, ported** | `MUSL-FULL OK`, POSIX I/O probe, guest transcript in `make test-sdk-cc` logs |
| C++17 with libc++ (exceptions, RTTI, containers, `std::thread`) | **full library, ported** | `CXX-FULL OK`, `CXX-THREADS OK` |
| pthreads / mutexes / futexes / condition variables | **implemented** | `THREADS OK` (4 threads, counter=4000) |
| Rust `std` (`Vec`, `String`, `HashMap`, `thread`, `fs`, `println!`) | **implemented** | `STD OK`, `make test-sdk-rust-std` |
| In-guest C compiler (TinyCC) | **implemented** | `make test-sdk-cc` on BIOS + UEFI |
| In-guest GCC/G++ package closure | **implemented** | `make test-toolchain-guest` (fresh FFS2, guest `pkg`) |
| In-guest Clang/LLVM/lld package closure | **implemented** | `make test-toolchain-guest` |
| In-guest Rust 1.100 + std package closure | **implemented** | `make test-toolchain-guest` |
| In-guest CPython 3.12 + headers package closure | **implemented** | `make test-toolchain-guest` (C extension + embedding) |
| In-guest Node.js 18 + N-API headers package closure | **implemented** | `make test-toolchain-guest` (N-API addon) |
| Native-ABI C/C++/Rust output built by in-guest drivers | **implemented** | `ferrum-cc`, `ferrum-c++`, `ferrum-rustc`; `make test-toolchain-guest` |
| Fully static Linux-ABI output (`-static`, no `PT_INTERP`) | **implemented** | `STATIC OK` in `make test-toolchain` / `test-toolchain-guest` |
| CPython interactive REPL | **implemented** | `>>> 42`/`'ferrum'` transcript in the same gates |
| CPython `ssl`/`sqlite3`/`http.server`/`urllib`/loopback socket | **implemented** | `PYMOD-*` markers; certificate *verification against a real CA* is not claimed |
| Node.js timers/`http` server+client/`fs` | **implemented** | `NODEHTTP-*` markers; TLS/`npm` are not claimed |
| Dynamic linking / `dlopen` for the musl runtime | **absent** | — |

The in-tree subset (`libferrumc.a` + `libferrumcxx.a`) remains the fast path
for the SDK samples and for programs that only need the native syscall layer.
The full runtime is a separate build (`make sdk-musl`) and is what a program
links against when it needs the complete C/C++ library.

```sh
make sdk                     # subset sysroot + samples (fast)
make sdk-musl                # musl (ISO C/POSIX) + libc++ (exceptions, RTTI, threads)
make sdk-tcc                 # the in-guest C compiler and its guest sysroot
make test-sdk                # host: subset ELF/ABI + syscall table
make test-sdk-guest          # BIOS+UEFI: subset samples
make test-sdk-cc             # BIOS+UEFI: compile and run C inside the guest
make test-sdk-full-runtime   # BIOS+UEFI: musl C/POSIX, libc++ exceptions/RTTI, pthreads
make test-sdk-rust-std       # BIOS+UEFI: Rust std program
make test-sdk-full           # all of the above
```

## Host requirements

| Tool | Version used for the evidence | Role |
|---|---|---|
| `clang` / `clang++` | Ubuntu clang 18.1.3 | compiler, `lld` driver, freestanding headers |
| `ld.lld` | Ubuntu LLD 18.1.3 | linker |
| `rustc` + `cargo` | rustc 1.100.0 | Rust programs, `std` via `-Z build-std` |
| `rust-src` component | 1.100.0 | `core`/`alloc`/`std` sources |
| compiler-rt builtins | `llvm-18/.../libclang_rt.builtins-x86_64.a` | `__udivti3`, `__multi3`, … |
| `binutils` | GNU 2.42 | `readelf`/`nm` used by the guard |

Override with `FERRUM_CC`, `FERRUM_CXX`, `FERRUM_RUSTC`, `FERRUM_CARGO`,
`FERRUM_AR`, `FERRUM_SYSROOT`.

Licensing: the SDK itself is MIT.  The full runtime vendors **musl 1.2.5**
(MIT) and **LLVM 18.1.3 libc++/libc++abi/libunwind** (Apache-2.0 WITH
LLVM-exception).  The in-guest compiler vendors **TinyCC 0.9.28rc**
(LGPL-2.1-or-later; see `third_party/tinycc/RELICENSING`).  No GPL code is
linked into the kernel or the SDK archives.

## Layout

```
tools/ferrum-sdk/
  ferrum-cc, ferrum-c++           subset C and C++ drivers
  ferrum-rustc                    subset Rust driver
  ferrum-cc.py, ferrum-rustc.py   implementations
  elfguard.py                     ELF/ABI + native-syscall guard
  build-libs.sh                   build libferrumc.a / libferrumcxx.a
  install.sh                      assemble the subset sysroot
  lib/ferrum.ld, ferrum-tls.ld    static ET_EXEC linker scripts
  lib/crt0.S                      subset startup
  lib/include, lib/src            subset headers and runtime
  rust/x86_64-ferrum.json         subset Rust target (core + alloc)
  rust/x86_64-ferrum-std.json     Rust std target (os=linux, env=musl)
  rust/link-ferrum-std.sh         std linker wrapper (musl + libunwind)
  rust/ferrum/                    the no_std `ferrum` crate
  tcc/config.h                    TinyCC target configuration
  tcc/build-guest-tcc.sh          build the guest compiler + sysroot
  samples/                        hello.c fileio.c alloc.c tls.c cxx.cpp
                                  rust.rs rust-tls.rs
third_party/musl/                 musl 1.2.5 + ferrum/ port overlay
third_party/llvm/                 libcxx, libcxxabi, libunwind (pruned)
third_party/tinycc/               TinyCC 0.9.28rc
tests/sdk/abitest.c               conformance probe (printf, errno, mmap, clocks)
tests/sdk/alloctest.c             allocator stress
tests/sdk/badabi.c                Linux-syscall-number negative control
tests/sdk/cc/                     C programs compiled inside the guest
tests/sdk/cc_guest.py             in-guest compiler gate
tests/sdk/stdapp/                 Rust std program
tests/sdk/std_guest.py            Rust std gate
tests/sdk/negative_test.py        malformed-ELF rejection
tests/sdk/sdk_test.py             subset host gate
tests/sdk/sdk_guest.py            subset guest gate
```

`sysroot/` and `build/` under `tools/ferrum-sdk/` are generated and ignored.

## Entry contract

`user/userlib.rs` and `docs/SYSCALL_ABI.md` define the native entry state:

* `RDI` = `argc`, `RSI` = `&argv[0]`;
* `RSP` points at `[argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv…]`.

The subset crt0 (`lib/crt0.S`) re-reads `argc`/`argv` from `RSP`, derives
`envp`, aligns the stack and calls `__ferrum_crt_enter(argc, argv, envp)`.
The full runtime uses `third_party/musl/ferrum/crt0.S`, which enters musl's
`__libc_start_main`; that installs the TCB/TLS, runs `.init_array` and calls
`main`.

## Full C runtime: musl 1.2.5

The complete musl C library is built for the native ABI by
`third_party/musl/build-ferrum.sh`.  The vendored tree is byte-identical to
upstream; the port is an overlay in `third_party/musl/ferrum/`:

| File | Role |
|---|---|
| `syscall_arch.h` | replaces musl's raw-Linux `__syscallN` with the translator |
| `native_abi.h` | native numbers, errno space, open flags, wire structs |
| `translate.c` | Linux number → native call: path+length, stat synthesis, `getdents` from `SYS_READDIR`, mmap, clocks, futex, signals |
| `init_tls.c` | static TLS from the linker-emitted `__ferrum_tls_desc` (no `AT_PHDR`) |
| `clone.c` | `__clone` over `SYS_THREAD_CREATE`, CLONE_CHILD_CLEARTID emulation |
| `__set_thread_area.s` | `SYS_SET_TLS` (88) |
| `__unmapself.s` | thread teardown |
| `syscall_cp.s` | cancellation-point path (the current build routes through the C helper) |
| `crt0.S`, `start.c` | native entry → musl `__libc_start_main` |
| `start_init.c` | registers `.eh_frame` with libunwind, then runs `.init_array` |

Output: `tools/ferrum-sdk/build/musl/{libc.a,include/}`.

Guest evidence: a program using `printf` with floats/`%e`, `qsort`, `bsearch`,
`strtod`, ctype, `div`, `malloc`, `sqrt`, and `open`/`write`/`lseek`/`read`/
`stat`/`opendir`/`readdir`/`unlink`/`rmdir`/`getcwd`/`strerror` prints
`MUSL-FULL OK` and exits 0.  Static TLS (`TLS tv=9`), `fs:0` and
`pthread_self()` identity also pass.

Limits: a POSIX function whose syscall the translator does not map returns
`ENOSYS` rather than pretending.  Networking sockets, `fork`/`execve`,
`mount`, `ptrace` and similar kernel-privileged operations are not part of
this port.

## Full C++ runtime: libc++ 18.1.3

`third_party/musl/build-cxx.sh` builds **libunwind**, **libc++abi** and
**libc++** freestanding against the musl port with exceptions and RTTI on.
Output: `tools/ferrum-sdk/build/cxx/{libunwind.a,libc++abi.a,libc++.a}` plus a
generated `include/` config site.

Two problems were specific to this image shape:

1. A static `ET_EXEC` at `0x10000400000` has no `AT_PHDR` (its ELF header is
   outside the first `PT_LOAD`), so `dl_iterate_phdr` cannot find `.eh_frame`.
   libunwind is built with `-D_LIBUNWIND_IS_BAREMETAL`; it takes the range from
   `__eh_frame_start`/`__eh_frame_end` and scans it.
2. The FDE table must be registered after `__init_libc` installs the thread
   pointer and before any constructor can throw.  `ferrum/start_init.c`
   overrides musl's weak `__libc_start_init` to do exactly that.

Guest evidence (`CXX-FULL OK`): five nested frames unwound with destructors
running, a typed `catch`, RTTI (`typeid`, `dynamic_cast`), `std::vector`,
`std::string`, `std::map`, `std::unique_ptr`, `std::function` and
`std::sort`.  `CXX-THREADS OK`: four `std::thread` workers under
`std::mutex`/`std::lock_guard`, and `std::condition_variable` with a predicate.

Limits: this is integration evidence, not a libc++ conformance run.
`<filesystem>`, locale/timezone data and anything needing an unmapped syscall
are not claimed.

## pthreads

musl's thread implementation runs on the native calls:

* `SYS_futex` (92) is translated from Linux `WAIT`/`WAKE`/`REQUEUE`;
* `__clone` becomes `SYS_THREAD_CREATE` (84), with the start record on the
  heap (musl's `start_args` live at the top of the new stack);
* the fourth syscall argument is pinned to `%r10`;
* `CLONE_CHILD_CLEARTID` is emulated in userland: a `(tid → ctid)` table is
  registered from `SYS_set_tid_address` and `__clone`, and the word is cleared
  and futex-woken on both thread-exit paths;
* Linux `exit` (60) ends one thread, `exit_group` (231) ends the process.

Guest evidence: four threads, a shared `pthread_mutex_t`, 4000 increments,
join return values 0/10/20/30, `THREADS OK`.

## Rust `std`

`rust/x86_64-ferrum-std.json` is a second target spec with
`os = "linux", env = "musl"`.  That is only a `cfg` choice: it makes std's
unix `sys` module and the `libc` crate select their POSIX paths, and every
libc call then lands in the musl port and its translator.  The output is still
a static native `ET_EXEC` at `0x10000400000` with no interpreter.

`rust/link-ferrum-std.sh` is the linker wrapper: it drops the Linux-only
`-lc/-lpthread/-ldl/...` arguments, adds the musl crt0 and `libc.a`,
libunwind (std's backtrace references `_Unwind_*` even with `panic=abort`),
libc++abi (libunwind's internal RTTI needs its `type_info` vtables) and a
three-symbol shim for the new/unexpected/terminate handlers libc++abi expects
from libc++.

`make test-sdk-rust-std` builds `tests/sdk/stdapp` with
`cargo -Z build-std=std,panic_abort` and runs it on BIOS + UEFI.  Guest
evidence (`STD OK`): a 1000-element `Vec`, `String`, `HashMap`,
`std::fs::write/read_to_string/remove_file`, `println!`, and four
`std::thread` workers under `Arc<Mutex<u64>>` with counter=1000.

Limits: `std::process::Command`, async I/O, networking and anything that needs
an unmapped syscall are not claimed.  The first build compiles std (~4
minutes) and needs the cargo registry crates std depends on.

## In-guest C compiler: TinyCC

`make sdk-tcc` builds **TinyCC 0.9.28rc** for the native ABI against the musl
port (`tools/ferrum-sdk/tcc/build-guest-tcc.sh`).  The result is a 523,032-byte
static `ET_EXEC` at `0x10000400000` with no interpreter.  It runs inside the
guest:

```
ferrum:/# run /disk/bin/tcc /disk/sdkcc/hello.c -o /disk/sdkcc/hello
ferrum:/# run /disk/sdkcc/hello
hello from the in-guest tcc: argc=1
  argv[0]=/disk/sdkcc/hello
```

The port is two target edits applied to a scratch copy (the vendored tree
stays pristine) plus `tcc/config.h`:

* `x86_64-link.c`: `ELF_START_ADDR` is `0x10000400000`;
* `libtcc.c`: `tcc_new()` defaults to static linking.

The build also assembles the guest sysroot a compiled program links against:
`crt1.o` (musl crt0), empty `crti.o`/`crtn.o`, musl `libc.a` and headers, and
`libtcc1.a`.  `tests/sdk/cc_guest.py` stages it at `/disk/lib/tcc` and runs
three compile+run cases, a two-source link, and `-c` followed by an object
link, on BIOS and UEFI.

Limits: TinyCC itself is C only.  The C++ and Rust paths in this document use
the separately packaged GCC/Clang/rustc drivers; TinyCC has no in-guest
C++/Rust front end and no separate guest `as`/`ld` (its own linker is used).

## Subset runtime (`libferrumc.a`, `libferrumcxx.a`)

The in-tree subset remains for the samples and for small native programs.
Every call reaches the native kernel table directly.

| Area | Provided |
|---|---|
| process | `exit`, `_exit`, `abort`, `atexit`, `__cxa_atexit`, `__cxa_finalize`, `getpid`, `getppid`, `sleep`, `usleep` |
| file I/O | `open`, `close`, `read`, `write`, `lseek`, `fstat`, `stat`, `lstat`, `truncate`, `ftruncate`, `unlink`, `rmdir`, `mkdir`, `rename`, `chmod`, `dup2`, `pipe` |
| memory | `mmap`, `munmap`, `sbrk`, `malloc`, `calloc`, `realloc`, `free`, `aligned_alloc`, `memalign`, `posix_memalign` |
| formatted output | `printf`, `fprintf`, `dprintf`, `snprintf`, `vsnprintf`, `sprintf`, `asprintf`, `puts`, `putchar`, `fputs`, `fputc` |
| string/memory | `memcpy`, `memmove`, `memset`, `memcmp`, `memchr`, `strlen`, `strnlen`, `strcmp`, `strncmp`, `strcpy`, `strncpy`, `strcat`, `strncat`, `strchr`, `strrchr`, `strstr`, `strdup`, `strndup` |
| conversion | `strtol`, `strtoul`, `strtoll`, `strtoull`, `atoi`, `atol`, `abs`, `labs`, `llabs` |
| ctype | ASCII predicates and `tolower`/`toupper` |
| process/system | `spawn`, `wait_pid`, `kill`, `uptime_ms`, `clock_gettime_ns`, `getrandom`, `uname_text`, `getenv` |
| stdio | `stdin`/`stdout`/`stderr`, `fdopen`, `fopen`, `fclose`, `fread`, `fwrite`, `fflush` |

The subset `printf` has no floating-point conversion (`%f` prints literally)
and there is no `scanf`.  The full runtime has both.

The subset C++ archive is `-fno-exceptions -fno-rtti` and provides only
`new`/`delete`, `__cxa_atexit`/`__cxa_finalize`, guard stubs, pure-virtual
reporting and `<new>`.  The full libc++ runtime is the one with exceptions,
RTTI and containers.

### One errno wart

The shared VFS returns Linux-style codes and its "not found" value is **-2**,
which collides with native `ENOMEM`.  The subset's `errno.h` provides
`ferrum_errno_is_missing(errno)`; the full runtime's translator maps `-2` from
path calls to `ENOENT`.

`mmap` protects with the native encoding: bit 0 = writable, bit 1 =
executable.  There is no read-only anonymous mapping.

## The ELF/ABI guard

`elfguard.py` enforces, per subset image:

1. **Header** — ELF64 LE, `ET_EXEC`, x86-64, `e_entry == 0x10000400000`.
2. **Segments** — two `PT_LOAD`s (R+X at the base, R+W), page aligned; no W+X,
   no `PT_INTERP`, no `PT_DYNAMIC`, no `DT_NEEDED`.
3. **Symbols** — no undefined symbols and no relocation sections.
4. **Marker** — the `FERRUMOS-NATIVE-ABI-V2` string from the SDK syscall layer.
5. **Syscall sites** — every `syscall` in the executable segment lies inside a
   `ferrum_syscall*` stub; no immediate above 105 is loaded into RAX.
6. **Repository contract** — `user/validate.sh --mode static`.

The full runtime and the in-guest compiler are not subset images: they use
the musl translator (which contains raw `syscall` instructions by design), so
the subset guard is not applied to them.  They are checked for the native
image shape (ET_EXEC at the base, no interpreter/dynamic segment) and run on
the guest.

`tests/sdk/sdk_test.py` also cross-checks 32 subset syscall numbers against
`kernel/src/syscall.rs` and `rust/ferrum/src/abi.rs`, and greps the subset
sources and binaries for `int $0x80`, `ld-linux`, `libc.so` and `std` symbols.

## Known limits and non-claims

* The TinyCC/subset path is C only.  The full Linux-ABI package closure has
  GCC `g++` and `rustc`; those are separate from the subset sysroot and are
  covered by `make test-toolchain-guest`.
* No dynamic linking or `dlopen` for the musl runtime.  The native ABI's
  separate `ld-ferrum`/`PT_INTERP` path is for the in-tree runtime, not for a
  musl-built DSO, and there is no `dlopen`.
* No `std::process::Command`, async I/O, networking or locale/timezone data
  for Rust `std`; no libc++ conformance claim.
* A POSIX function whose syscall is not in the translator returns `ENOSYS`.
* The SDK subset writes a local sysroot only; the separate `.fpkg` repository
  is built by `tools/toolchain/make_pkg.py` and installed by the guest `pkg`
  manager (see `make test-toolchain-guest`).
* No physical-hardware validation: all guest evidence is QEMU TCG, BIOS and
  UEFI.
* The Rust `std` build needs the cargo registry crates std depends on and the
  `rust-src` component; the first build is several minutes.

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
| GCC C/C++ (host-PIE `cc1`/`cc1plus`) | 13.3.0 | `/disk/tc/gcc`, wrappers `/disk/tc/wrap/gcc`/`g++` |
| Clang / LLVM / lld | 18.1.3 (Ubuntu 24.04, glibc 2.39) | `/disk/tc/bin`, `/disk/tc/lib/clang/18` |
| glibc + libstdc++ 13 sysroot | glibc 2.39, GCC 13.3.0 | `/disk/tc/sysroot` |
| GNU binutils (`as`/`ld.bfd`/`ar`/`objcopy`/...) | 2.42 | `/disk/tc/binutils/bin` |
| Native-ABI runtime + drivers (`ferrum-cc`/`ferrum-c++`/`ferrum-rustc`) | musl 1.2.5 + libc++ 18.1.3 + x86_64-ferrum Rust core/alloc | `/disk/tc/native` |
| CPython | 3.12.3 | `/disk/tc/python` |
| Node.js (Ubuntu `libnode` split) | 18.19.1 | `/disk/tc/node` |
| rustc + `x86_64-unknown-linux-gnu` std | 1.100.0 | `/disk/tc/rust` |

The full toolchain volume is ~1.5 GiB apparent / ~1.05 GiB of data.  The
host-PIE GCC install tree adds ~95 MiB (stripped cc1 38 MiB, cc1plus
40 MiB).  The largest pieces remain LLVM's `libLLVM` (118 MiB),
`libclang-cpp` (62 MiB), the Rust driver (157 MiB), Rust's LLVM (199 MiB)
and the Rust std rlibs/rmeta (161 MiB).  They are shared libraries loaded at high addresses, so the 4..16
MiB Linux main-image window only has to hold the small driver executables.

### Why the Linux ABI, not a native port

The native ABI requires a static `ET_EXEC` at `0x10000400000` with no
interpreter.  A static Clang/`cc1` has >30 MiB of text and cannot fit the
16 MiB Linux/native image window; the Linux ABI can map the code in
`libLLVM`/`libclang-cpp` above 4 GiB and run the tiny driver below 16 MiB.
The C/C++ drivers therefore produce ordinary dynamic Linux ELF through the
Linux ABI.

The distro GCC C/C++ front ends cannot run directly: Ubuntu 24.04's `cc1`
is a 30.5 MiB non-PIE `ET_EXEC` whose `PT_LOAD`s span
`0x400000..0x22e0000` (gcc-14: 34.4 MiB to `0x26c0000`, `cc1plus` 36.6 MiB
to `0x28d0000`), and the Linux main-image window is `4..16 MiB`.  The volume
therefore carries **GCC 13.3.0 built from source with PIE host front ends**:
`tools/toolchain/build_gcc.sh` configures with explicit build/host/target
triples and flips GCC 13's generated `NO_PIE_CFLAGS`/`NO_PIE_FLAG` from
`-fno-PIE`/`-no-pie` to `-fPIE`/`-pie` (GCC 13.3 predates
`--enable-host-pie`).  The resulting `cc1` and `cc1plus` are `ET_DYN` and
load in the high arena like Clang's libraries; the OS bases a PIE whose
relative extent exceeds the 4..16 MiB window at 4 TiB and gives it a
256 MiB `brk` headroom after its BSS (`docs/LINUX_ABI.md`), so the 38 MiB
front ends do not need a widened low window.  The driver is configured for
`/disk/tc/gcc`, so it finds its own `libexec` and `lib` trees, and the
wrappers add the Ubuntu glibc/libstdc++ 13.3 sysroot and the GNU assembler
and BFD linker.  `make gcc-pie` builds it; `stage_gcc` refuses to stage a
front end that is not `ET_DYN`.  The build disables fixincludes (and removes
a generated `include-fixed` tree when reusing an install): its `pthread.h`
otherwise shadows the sysroot glibc header and makes libstdc++'s
`PTHREAD_COND_INITIALIZER` fail in C++17 thread code.  The host tools are
linked with `-z x86-64-v2` so a static libstdc++ input cannot make the ELF
note claim AVX-512 support the baseline code does not use.

The same volume also carries the **native-ABI** path: `ferrum-cc` and
`ferrum-c++` run Clang inside the guest to compile C/C++ against the musl +
libc++ runtime and link a static native `ET_EXEC` at `0x10000400000` with
the SDK linker script, `crt0.S` and `ld.lld`.  Those images run on the bare
FerrumOS syscall ABI, not through the Linux ABI.  This makes the guest
self-hosting for native C/C++ as well as Linux-ABI programs.

`ferrum-rustc` adds the native Rust SDK path.  `cargo -Z build-std` needs
`rust-src` and a registry, so the host SDK build produces `core`, `alloc` and
`compiler_builtins` for the custom `x86_64-ferrum` target once; the image
stages those rlibs, the `ferrum` crate rlib and `crt0-rust.o` as libraries.
The guest driver invokes the guest `rustc 1.100.0`, the target JSON and the
guest `ld.lld` directly; no cargo, rust-src or host compiler is involved.
The result is the same static `ET_EXEC` shape and runs through `run`.

### Image layout and guest commands

The memory-friendly layout is three volumes and a **4 GiB** guest
(Clang's 188 MiB of `libclang-cpp`+`libLLVM` plus the Rust driver need more
than the old 1536 MiB test size; 1536 MiB can make the first Clang start
fail under TCG):

* a 256 MiB BIOS boot image with the kernel and ESP but **no data
  partition** (`build/toolchain-boot.img`);
* the toolchain FFS2 (`build/toolchain-ffs2.img`), attached as the second
  AHCI disk and mounted at `/disk`;
* a 16 MiB FFS2 (`build/toolchain-node.img`) with the five builtin JS files
  Ubuntu's `libnode` externalizes, mounted read-only at
  `/usr/share/nodejs` (the gate creates that directory first, so it works
  with a desktop initrd that already owns `/usr/share`).

From the guest shell:

```sh
mount ffs2 ahci1:0 /disk
run /bin/mkdir -p /usr/share/nodejs
mount ffs2 ahci2:0 /usr/share/nodejs ro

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

# Native-ABI C/C++/Rust (static ET_EXEC at 0x10000400000, no Linux ABI):
linux /disk/bin/dash /disk/tc/wrap/ferrum-cc -O2 \
    -o /disk/tc/out/native-hello /disk/tc/native/src/native_hello.c
run /disk/tc/out/native-hello
linux /disk/bin/dash /disk/tc/wrap/ferrum-c++ -std=c++17 -O2 \
    -o /disk/tc/out/native-cxx /disk/tc/native/src/cxx_full.cpp
run /disk/tc/out/native-cxx
linux /disk/bin/dash /disk/tc/wrap/ferrum-rustc -O \
    -o /disk/tc/out/native-rust /disk/tc/native/src/native_hello.rs
run /disk/tc/out/native-rust

# GNU binutils: Clang driving the real assembler/static linker.
linux /disk/bin/dash /disk/tc/wrap/clang-gnu -O2 \
    -o /disk/tc/out/gnuhello /disk/tc/src/hello.c
linux /disk/tc/out/gnuhello

# GCC 13.3.0 with PIE cc1/cc1plus (high arena), GNU as/ld.
linux /disk/bin/dash /disk/tc/wrap/gcc -O2 \
    -o /disk/tc/out/gcchello /disk/tc/src/hello.c
linux /disk/tc/out/gcchello
linux /disk/bin/dash /disk/tc/wrap/g++ -std=c++17 -O2 -pthread \
    -o /disk/tc/out/gcccxx /disk/tc/src/cxx_threads.cpp
linux /disk/tc/out/gcccxx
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
make sdk-musl             # musl + libc++ native runtime (staged in the volume)
make gcc-pie              # GCC 13.3.0 with ET_DYN cc1/cc1plus
make toolchain-image      # tools/toolchain/build_image.py
make test-toolchain       # tests/toolchain/guest_toolchain_test.py
```

`toolchain-image` depends on `sdk-musl`, `gcc-pie` and `hostfs`; the
builder fails with a named missing file rather than staging an incomplete
volume.

`make test-toolchain` builds the three volumes if missing, boots **BIOS and
UEFI** (OVMF pflash) in turn, mounts the toolchain and Node volumes,
compiles and runs C, C++17, pthreads/libm/dlopen, LLVM IR, GNU
`as`+`ld.bfd`, GCC C and C++17, Python, Node and Rust, and then reads the
guest-produced `.bc` and ELF files back with `hostfs` for a host-side
`llvm-dis`/`readelf` check.  The gate also builds a CPython C extension, a
Node N-API addon, and native-ABI C/C++/pthread/TLS programs inside the
guest and loads or runs each one.  Nothing on the host compiles a guest
program.  Use `--mode bios|uefi|both` to select one firmware;
`FERRUM_QEMU_ACCEL=kvm` runs the same gate under KVM when `/dev/kvm` is
available.  The gate uses **4 GiB** of guest RAM: the first Clang start
loads 188 MiB of `libclang-cpp`+`libLLVM`, and 1536 MiB can fail under TCG.

### Packaging

`tools/toolchain/make_pkg.py` builds the v1 `.fpkg` set as a self-contained
local repository.  The v1 wire cap is **512 entries** per package; the byte
caps are 256 MiB per entry, 2 GiB per payload, 2 GiB + 64 MiB for the package
file and 192 KiB for the manifest.  File count, not bytes, is what the
compiler trees exceed, so the builder splits by file count (400 files per
package) and keeps the Rust driver/LLVM in a v1 package because Rust's
private LLVM is 208 MiB, below the 256 MiB entry cap.  `install-order.txt`
and `SHA256SUMS` are written into `build/toolchain-repo/`.
The payload never names a host path: the guest `pkg` installer extracts only
the package bytes, and the packages above are enough to install GCC C/C++17,
Clang C/C++17, LLVM tools, Rust std, CPython with headers and Node with N-API
headers on an empty FFS2.

| Package group | Content |
|---|---|
| `ferrum-toolchain-base-01` | glibc/libstdc++ runtime libraries, `/lib64` loader, `dash`, GNU binutils, wrappers and probe sources |
| `ferrum-toolchain-sysroot-NN` | `/tc/sysroot`: C/C++ headers, crt objects, linker-visible libraries and the static archives (`libc.a`, `libm.a`, `libstdc++.a`, `libgcc.a`, `libpthread.a`, …) for `-static` |
| `ferrum-toolchain-gcc-NN` | GCC 13.3.0 driver, PIE `cc1`/`cc1plus`, libgcc, internal headers |
| `ferrum-toolchain-clang-NN` | Clang/Clang++/lld/LLVM tools |
| `ferrum-toolchain-clangrt-NN` | Clang builtin headers and compiler-rt builtins |
| `ferrum-toolchain-llvm-NN` | `libLLVM` and `libclang-cpp` in `/lib` |
| `ferrum-toolchain-rust-NN` | rustc 1.100.0, `librustc_driver`, Rust's LLVM and the `x86_64-unknown-linux-gnu` std sysroot |
| `ferrum-toolchain-python-NN` | CPython 3.12 interpreter, standard library and C API headers |
| `ferrum-toolchain-node-NN` | Node.js 18 binary, N-API headers and the five externalized builtin scripts |
| `ferrum-toolchain-native-NN` | native-ABI musl/libc++ headers and archives, Rust native target sysroot and the `ferrum-cc`/`ferrum-c++`/`ferrum-rustc` drivers |
| `ferrum-toolchain-meta-01` | manifest, licenses and check script |

Every compiler group declares `ferrum-toolchain-base-01` as a dependency.
The payload never names a host path: the guest `pkg` installer extracts only
the package bytes, and the packages above are enough to install and use GCC
C/C++17, Clang C/C++17 with LLVM/lld, Rust `std`, CPython with its C API
headers and Node.js with its N-API headers on an empty FFS2 image.

`make test-toolchain-pkg` builds a fresh FFS2 volume and a read-only FFS2
package repository volume, injects the freshly built native `pkg` into the
empty image, installs every package through the guest manager, and compiles
and runs the four C/C++ programs from `/disk/tc` installed by the packages.
Package payload staging uses a 4 MiB `.bss` buffer because each FFS2 write
is a COW metadata transaction; the first 256 KiB version spent 45 minutes on
the 124 MiB base package, the 4 MiB version takes 89 seconds.

`make test-toolchain-guest` installs the **full closure** (the C/C++ sets,
Rust with std, CPython, Node and the native-ABI runtime) into a fresh 4 GiB
FFS2 image, then compiles and runs the C11/C++17/Rust/Python/Node/native
programs described below.  UEFI boots the same installed volume and
reinstalls the meta package through `pkg`, so both the installer and the
installed runtimes are exercised on both firmware paths.  The main
`make test-toolchain` gate continues to use the host-staged volume and covers
BIOS + UEFI with a shorter command list.

`make test-toolchain-package` is the single-package path: `tools/toolchain/make_pkg.py --volumes`
turns the whole staged tree into one `FERRPKG2`
`ferrum-toolchain-1.0.0-x86_64.fpkg` (5,624 files, 1,175,632,108 payload bytes,
a 199 MiB Rust LLVM DSO) plus a read-only repository FFS2 and a fresh 2 GiB
target FFS2.  The gate boots, installs that one package through the guest
`pkg` manager, runs `pkg info`/`pkg verify` over every installed file and
then compiles/runs from the installed tree on BIOS and UEFI.  The package is
built with `mkpkg --format 2`, which streams to disk and hashes each file once
through the on-demand-compiled `tools/hosthash.c`; the same v2 total
(2 GiB) and entry (256 MiB) caps are enforced by the guest parser.
`make toolchain-gcc-pkg` builds the smaller standalone
`ferrum-toolchain-gcc-1.0.0-x86_64.fpkg` (tc/gcc plus the gcc/g++ wrappers)
for a split runtime/base install.

### Final package gate and the ELF shape contract (2026-12-03)

`tests/toolchain/guest_pkg_final.py` is the bounded final-evidence entry
point.  It runs the same 22-package closure and compile/run matrix as
`make test-toolchain-guest`, but uses its own target image
(`build/toolchain-guest-target-final.img`) and omits the whole-tree
`pkg check` audit; the standard gate keeps that audit, while the final gate
still runs `pkg verify` and the UEFI meta/Node reinstalls.

The host artifact check does not demand one ELF type.  Every probe started
with `linux` must be an ELF64 x86-64 executable with
`PT_INTERP=/lib64/ld-linux-x86-64.so.2` and a `libc.so.6` dependency; an
`ET_EXEC` must place its entry in the 4..16 MiB Linux window.  This matters
because the in-volume GCC driver is not configured with
`--enable-default-pie`: `gcc`/`g++` produce dynamic `ET_EXEC` at about
`0x401000`, while Clang and rustc produce PIE `ET_DYN`.  Both shapes are
loaded by the FerrumOS Linux ABI (`docs/LINUX_ABI.md`).  A native image is a
static `ET_EXEC` at `0x10000400000` with no interpreter or dynamic segment,
which is exactly what the same check requires for the `ferrum-cc` probes.
The check therefore tests the probe's ABI contract (interpreter, libc and
window), not an incidental driver default; accepting both shapes is not a
weakened pass.

### Grouped-commit package install (2026-12-03)

`pkg` brackets a `/disk` install with native `SYS_FS_TXN` (110).  The first
implementation wrote COW metadata per mutation but deferred only the
superblock; on the shared TCG host that cut the focused base+sysroot-01 pair
from 144.4 s / 454.8 s to 116.2 s / 355.3 s.  Rebuilding the free, refcount
and root trees for every file operation still dominated.

The final implementation keeps the whole batch in the writable `Writer`'s
in-memory dirty overlay.  Data blocks are written as the writes arrive,
metadata is not; reads consult the writer's inode, extent, directory and
checksum maps (including mounted-directory `readdir`), and `finish_batch`
path-copies every changed tree once, flushes and publishes one generation.
A crash before that commit leaves the previous superblock and its complete
metadata trees authoritative; data blocks were allocated from its free tree
and remain free after remount.  Task exit and `SIGKILL` publish and clear the
batch, so no mount remains in group-commit mode.

Focused TCG install (same worktree; host load and other guests were not
controlled, so these are wall-clock observations, not a hardware claim):

| package | per-operation | group commit | dirty overlay |
|---|---|---|---|
| `ferrum-toolchain-base-01` | 144.4 s | 116.2 s | 34.1 s |
| `ferrum-toolchain-sysroot-01` | 454.8 s | 355.3 s | 16.2 s |

The focused crash gate hard-killed QEMU after 40 staged writes: the previous
generation (8) was selected, strict `fsck.ffs2 --check` was clean, the
pre-batch baseline file was readable, all 40 staged files were absent, and
the free-block count was unchanged (delta 0).  A normal exit and an external
`spawn`+`kill` then published their writes, advanced the durable generation
8 -> 11, left `dirty=0 pending=0`, and the next `SYS_FS_TXN` begin returned 0.

The derived package install test also exposed a VFS readdir cache gap: a
directory node created before its files could list no entries even though path
lookup found them, so `cp -r` of the Node `acorn` tree copied an empty `dist`.
`SYS_READDIR` now parses mounted directories from `mount::list` directly and
creates the same VFS child nodes lookup uses; memfs/initrd directories keep
the existing node-list walk.  The installed Node tree's
`tc/node/share/nodejs/acorn/dist/acorn.js` is now visible and copyable in the
install boot, not only after a reboot.

### TCG validation (2026-12-02)

A full run on the shared 4-core x86_64 workspace (no `/dev/kvm`) produced:

| Run | Command | Result |
|---|---|---|
| UEFI gate | `python3 tests/toolchain/guest_toolchain_test.py --image build/toolchain-boot.img --toolchain-fs build/toolchain-ffs2.img --node-fs build/toolchain-node.img --mode uefi --mem 4096` | PASS, exit 0 |
| BIOS gate | same with `--mode bios` | PASS, exit 0 |
| Package gate | `python3 tests/toolchain/pkg_install_test.py --mem 4096` | PASS, exit 0 |

The gate ran the full command list on both firmware paths: Clang/GCC C,
C++17 and pthreads, LLVM IR (`opt`/`llc`), GNU binutils, CPython and Node
probes, rustc `hello` and Rust `std`, and native-ABI C/C++/Rust/pthread/TLS.
The package run installed 32 `.fpkg` files (549,723,993 package bytes) into
an empty FFS2 image, then compiled and ran GCC C/C++17 and Clang C/C++17
from `/disk/tc`; the host read back all four ELFs and the guest-written
`installed.db`.

Measured wall-clock under QEMU TCG (serial time included, not a hardware
claim): first Clang start 399.7 s (UEFI) / 229.0 s (BIOS); Clang C compile
503.0 s / 263.5 s; GCC C compile 57.1 s / 100.4 s; Rust `hello` 430.4 s /
347.2 s; package install 65 min 41 s total, of which the 124 MiB base
package was 89.4 s and the four largest compiler packages 203-291 s each.

Artifacts: `build/toolchain-boot.img` SHA-256
`a7b1a9e96a508f7a589600fa152ce50f0c3beb8fa578396ba4c06aa0d54bc116`,
`build/toolchain-ffs2.img` (post-run) `f8e679fcee97c23bb5253416e9ca94ce1f9d4f8a2ad248b39bb9a7d13f39ba75`,
`build/toolchain-node.img` `5599325edbe306c4de170a44e0f10538b7d0b9ad685e3d6e59fa31ff7609c961`,
`build/kernel.bin` `fdf77df3d02f8fd8e9dec9a8b88f0315d143fc6517b0d225cbc5aaf5e78b9f79`;
package target/repository images
`72564135cf8d584e3fd470ff25c375e5e3b56bce5d1888ca8de85e6cfec1e2bc` /
`e4b93986a5d39329c948f2a280d14ad8fefa0ac4b5c868646de30127c859df4e`.

This is QEMU TCG x86_64 evidence, not physical-hardware validation.  The
concurrent host lanes make the timings wall-clock observations only.  The
package set covers the C/C++ compiler path; Rust, Python and Node remain
base-image content and are exercised by the staged-volume gate, not by
`test-toolchain-pkg`.

`pkg check` now audits the installed tree with a flat manifest index and
1 MiB `O_DIRECT` reads; `O_NO_SYMLINKS` rejects symlink components in one
atomic VFS walk.  On a 2048 MiB TCG guest the 26-package tree (5,295 files,
1,003,025,388 bytes) completed with exit 0 in 815 s guest time; see
`tests/toolchain/evidence-2026-12-02-bulk-check/`.

The table path itself is proven on the same installed tree:
`run /bin/pkg verify ferrum-toolchain-llvm` reports
`pkg: verify OK name=ferrum-toolchain-llvm files=205 bytes=11860944`,
exits 0 and takes 165.9 s.  That is a package-level CRC/manifest proof, not
the blocked whole-tree `pkg check`.

### The block-AIO poll window

`mount::read_at` holds an `IrqSpinLock` across the filesystem read, so a
file-backed page fault fills a libLLVM page with interrupts masked.  Under
TCG a tight poll in that state can starve QEMU's block-AIO bottom half: the
observed stuck guest had `RFLAGS.IF=0`, CR2 inside libLLVM and a task that
had mapped the library but touched only 3 MiB of it.  `kernel/src/block.rs::
poll_yield` now opens a one-instruction `sti; hlt; cli` window once per 256
polls when the scheduler is ready, giving the PIT and QEMU's main loop a
chance to run while the caller's spinlock still protects its data (the timer
only sets `need_resched`).  The full BIOS+UEFI gate now passes under TCG as well;
the first Clang load is still slow and is not presented as a performance
result.

### Page-cache ceiling

A rustc+lld link maps libLLVM twice (rustc and the linker child) and touches a
working set larger than the old 128 MiB page cache.  Mapped file pages could
not be evicted because the kernel had no reverse map, so the cache filled and
the `MAP_SHARED` output fault had no clean victim; lld then died in `writeEhdr`.
The cache ceiling was raised to **49152 pages (192 MiB)**, still inside the
16-bit frame-owner slot field and a 75% hash-table load, and the VFS now has a
Linux reverse-map reclaim callback: clean mapped cache pages are unmapped in
batches, so a cache full of clean mapped file pages no longer turns a
`MAP_SHARED` fault into SIGSEGV.  Dirty mapped pages remain pinned for their
explicit msync/writeback path, so a workload that keeps the cache entirely
dirty can still exhaust it.  The memfs `MAP_SHARED` path is separate and only
writes back files up to 2 MiB, so guest compiler output must target FFS2
(`/disk`), which the wrappers and gate do.

### Fully static deployment (`-static`, 2026-12-03)

The default wrappers produce dynamic Linux-ABI ELF: small images that share
`/disk/lib`.  That is the wrong shape for deploying a program to another
FerrumOS system, because the target needs the exact glibc/libstdc++ set.  The
volume therefore also carries every archive a `-static` link consumes:
`libc.a`, `libm.a`, `libpthread.a`, `libdl.a`, `librt.a`, `libutil.a`,
`libc_nonshared.a`, `libresolv.a`, `libmvec.a`, `libcrypt.a` from glibc,
`libstdc++.a`/`libsupc++.a` from GCC and `crtbeginT.o` (the static
start/end object, which is distinct from `crtbeginS.o`).  `libgcc.a`,
`libgcc_eh.a` and `crt1.o`/`crti.o`/`crtn.o` were already staged.

One trap worth recording: on Ubuntu 24.04 `/usr/lib/x86_64-linux-gnu/libm.a`
is a **GNU ld script** (`GROUP ( libm-2.39.a libmvec.a )`), and `libpthread.a`
is an empty archive.  Staging only the script produced a guest `-static -lm`
link that failed with `undefined reference to sqrt`.  The staged `libm.a` is
now the real 2.6 MiB `libm-2.39.a`; `libpthread.a` stays empty because glibc
merged pthreads into libc.  `tests/toolchain/staticc.c` is the C gate
(`-lm`, pthreads, qsort/bsearch, snprintf); `staticprobe.cpp` is the C++ gate.

`tests/toolchain/staticprobe.cpp` is the gate: templates (full and
specialised), `std::map`, `std::vector`, `std::sort`, `std::accumulate`,
`std::unique_ptr`, a virtual hierarchy with `dynamic_cast`/`typeid`, a thrown
and caught `std::runtime_error`, `std::function` over a function and a lambda,
and `std::thread`.  It is compiled with
`wrap/clang++ -std=c++17 -pthread -static -no-pie
-Wl,--image-base=0x400000` inside the guest.  Two flags are load-bearing:
`-static` alone still emits an ET_DYN PIE, and even `-no-pie` leaves the
first `PT_LOAD` at `0x200000`, below the 4 MiB Linux low window.  Linux
would refuse to map an image there too, so the kernel returns `ENOEXEC`;
`-Wl,--image-base=0x400000` places the ET_EXEC at the window base
(lld rejects GNU `-Ttext-segment`).  The gate
requires:

* the program prints `STATIC OK` and exits 0;
* `readelf -d` prints `There is no dynamic section in this file`;
* the host re-reads the image bytes and rejects any `PT_INTERP`/`INTERP` or
  dynamic section.

That is the deployment shape: the binary runs on a FerrumOS system with no
`/disk/lib` and no `/lib64` loader at all.  It is Linux-ABI static glibc, not
a native-ABI image; the native path is the separate `ferrum-cc`/`ferrum-c++`
driver.  Static linking is not a performance or security claim, and the
archives are still built by the host's GCC 13.3/glibc 2.39 (guest Clang
compiles the program and the guest `ld.lld` links the archives).

### Python REPL, `ssl`, `sqlite3` and HTTP over guest loopback (2026-12-03)

Two probes close the "CPython only ran a script" gap:

* `tests/toolchain/repl.sh` pipes lines to `python3 -i`.  The gate requires
  CPython's own interactive echo (`>>> 42`, `'ferrum'`, `>>> 12`,
  `[0, 1, 4, 9, 16]`), so a broken stdin path or a non-interactive fallback
  fails.
* `tests/toolchain/pyrepl.py --modules` proves `ssl.SSLContext`
  (`PROTOCOL_TLS_CLIENT`, `CERT_REQUIRED`, a non-empty cipher list),
  `sqlite3` on a real file with commit/select/unlink, `struct`/`hashlib`/
  `json`, and `http.server` + `urllib.request` + a raw `socket` connection
  over `127.0.0.1` on an ephemeral port.  No host network is used.

Non-claims: `ssl` is proved as a usable module and context, not as a TLS
handshake against a public CA; there is no PIP/venv/network install, no
`_ssl` certificate-store test, and `sqlite3` is the CPython extension module,
not a separate guest library.  The HTTP server binds the guest loopback only.

### Node.js timers, HTTP and filesystem (2026-12-03)

`tests/toolchain/nodehttp.js` runs on the in-guest Node 18.  It requires the
event loop to interleave `setTimeout`/`setImmediate`/`queueMicrotask`/
`Promise`, starts an `http.createServer` on `127.0.0.1:0`, performs two
sequential `http.get` requests with a custom header, checks the JSON body and
the returned `req.url`, closes the server, and round-trips a file through
`fs.promises`.  Markers: `NODETIMER order=`, `NODEHTTP port=`,
`NODEHTTP-SERVER requests=2`, `NODEHTTP-FS ok=1`, `NODEHTTP-OK true`.

Non-claims: no TLS/HTTPS, no `npm`/registry, no `node:test` suite, no
cluster/worker threads, and no external network.  The guest libnode still
needs the five externalized builtin scripts at `/usr/share/nodejs`.

### Non-claims

* By default the produced binaries are **Linux ABI** dynamic ELF, not native
  FerrumOS executables.  The GCC driver in this volume was built without
  `--enable-default-pie`, so its default output is a dynamic `ET_EXEC` at
  `0x400000`; Clang and rustc emit PIE `ET_DYN`.  Both carry
  `PT_INTERP=/lib64/ld-linux-x86-64.so.2` and `libc.so.6`.  The
  `ferrum-cc`/`ferrum-c++` path produces static native `ET_EXEC` at
  `0x10000400000` and runs them on the bare syscall ABI; neither path is a
  native port of LLVM itself.
* The GCC in this volume is **GCC 13.3.0 with PIE host front ends**, built
  with `--disable-bootstrap`; it is not a distro `cc1`.  `cc1`/`cc1plus`
  are `ET_DYN` and load in the high arena.  libstdc++/libgcc and the C++
  headers come from the Ubuntu 13.3 sysroot; `libgfortran`, LTO/plugins,
  sanitizers, `-m32` and the GCC testsuite are not built or claimed.
* Rust targets `x86_64-unknown-linux-gnu`, not `x86_64-ferrum`; Rust `std`
  for the native ABI is a separate SDK workstream.  `rust-src`, `cargo` and
  `-Z build-std` stay host-only: the image ships the prebuilt
  `core`/`alloc`/`compiler_builtins` rlibs for `x86_64-ferrum` and the guest
  `rustc` links programs against them.
* Fully static deployment needs `-static -no-pie -Wl,--image-base=0x400000`
  (or GNU ld's `-Wl,-Ttext-segment=0x400000`).  A plain `-static` link is an
  ET_DYN near `0x200000` and is refused by the kernel's Linux low window
  with `ENOEXEC`; that is the same refusal Linux would give for an image
  below its `mmap_min_addr`-style floor, not a FerrumOS-only restriction.
* Installation of this package closure through the guest `pkg` manager is
  proven for the C/C++ sets and the static archives (see
  `tests/toolchain/evidence-2026-12-05-pkg/`).  A complete 21-package
  install on one target was only partially observed: `ferrum-toolchain-
  python-01` installs in 318.9 s alone but stalled twice inside a long
  accumulated run, so the packaged CPython/native/LLVM/Rust closure is not
  claimed end to end.
* No sanitizer runtimes, debugger/lldb, `dlopen` toolchain plugins, LTO
  plugins or `clangd` are staged.  The Clang resource directory is pruned to
  x86_64 headers and compiler-rt builtins.
* Python and Node are Ubuntu 24.04 glibc 2.39 builds.  A CPython C
  extension and a Node N-API addon are compiled and loaded inside the
  guest; package managers, the npm registry, TLS/network and the full
  Python/Node test suites are not claimed.
* Node needs the five externalized builtin files on the support volume at
  `/usr/share/nodejs`; without that mount, requiring the affected builtins
  aborts in `BuiltinLoader`.  Simple scripts that never touch them can still
  start, but the gate always mounts the support volume.
* **BIOS Clang first-load cost (resolved 2026-12-02):** the old gate ceiling
  reported the first `clang --version` as a hang.  A focused TCG run
  (`llvm-ar --version`, which loads the 118 MiB `libLLVM`) reaches its banner
  in 64 s and exits 0 in 72 s; the full BIOS gate then passed with
  `clang-version` at 229 s once the first-command ceiling was raised to
  1200 s.  The 188 MiB `libclang-cpp`+`libLLVM` load is slow under TCG but
  not a loader failure.  This is wall-clock evidence, not a performance
  claim.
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
| `make sdk` | subset sysroot, archives and `crt0` |
| `make test-sdk` | host: 9 subset programs + 2 probes build, pass the guard and `validate.sh`; 7 malformed images rejected; syscall table matches the kernel |
| `make test-sdk-guest` | BIOS+UEFI: the 9 subset programs + Linux-number negative control |
| `make sdk-musl` | musl + libc++/libc++abi/libunwind built for the native ABI |
| `make test-sdk-full-runtime` | BIOS+UEFI: ISO C/POSIX probe, libc++ exceptions+RTTI+containers, 4 pthreads, 4 `std::thread` |
| `make test-sdk-cc` | BIOS+UEFI: TinyCC compiles and runs C inside the guest (3 compile+run cases, multi-file, `-c` + object link) |
| `make test-sdk-rust-std` | BIOS+UEFI: Rust `std` program (Vec/String/HashMap/thread/fs/println!) |
| `make test-sdk-full` | all of the above |
| `make test-toolchain` | **BIOS + UEFI**: in-guest GCC and Clang/LLVM C, C++17/pthreads, LLVM IR, GNU binutils, Python C extension, Node N-API addon, Rust std, and native-ABI C/C++/Rust/pthread/TLS builds and runs; `-static` C++17 (no interpreter/dynamic section), a CPython REPL and `ssl`/`sqlite3`/HTTP modules, and Node timers/HTTP/fs |
| `make test-toolchain-pkg` | BIOS: install the self-contained `.fpkg` repository into an **empty** FFS2 through the guest `pkg` manager, then compile and run GCC C/C++17 and Clang C/C++17 from the installed `/disk/tc` paths |
| `make test-toolchain-full` | the host SDK gate, the four guest SDK gates (subset, full runtime, TinyCC, Rust std), the staged-volume toolchain gate and the packaged `.fpkg` closure in one target |
| `make test-toolchain-guest` | **BIOS + UEFI**: install the full `.fpkg` closure (GCC/G++, Clang/LLVM/lld, Rust std, CPython, Node, native SDK) into a fresh FFS2, then compile and run C11, C++17/STL/exceptions/threads, Rust std, a CPython C extension and embedding binary, a Node N-API addon and native-ABI C/C++/Rust; plus `-static` C++17, the CPython REPL/ssl/sqlite3/HTTP probe and the Node timers/HTTP/fs probe |

`tests/sdk/sdk_test.py --no-build` reuses an existing sysroot;
`tests/sdk/sdk_guest.py --mode bios` runs one firmware only.

## Adding a program

Subset:

```sh
tools/ferrum-sdk/ferrum-cc myprog.c -o /tmp/myprog
hostfs --image ffs.img --put /tmp/myprog /bin/myprog
```

Full C/C++ (host cross-compile, link the musl/libc++ archives):

```sh
clang --target=x86_64-unknown-none -ffreestanding -nostdinc \
  -isystem tools/ferrum-sdk/build/musl/include -c myprog.c -o myprog.o
clang --target=x86_64-unknown-none -fuse-ld=lld -nostdlib -static \
  -Wl,-T,tools/ferrum-sdk/lib/ferrum.ld \
  third_party/musl/ferrum/crt0.S myprog.o \
  -Wl,--start-group tools/ferrum-sdk/build/musl/libc.a -Wl,--end-group \
  /usr/lib/llvm-18/lib/clang/18/lib/linux/libclang_rt.builtins-x86_64.a \
  -o /tmp/myprog
```

In the guest (C only):

```
ferrum:/# run /disk/bin/tcc /disk/myprog.c -o /disk/myprog
ferrum:/# run /disk/myprog
```
