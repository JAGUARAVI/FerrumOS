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

| Capability | State | Evidence |
|---|---|---|
| ISO C11 + POSIX.1-2008 (musl 1.2.5) | **full library, ported** | `MUSL-FULL OK`, POSIX I/O probe, guest transcript in `make test-sdk-cc` logs |
| C++17 with libc++ (exceptions, RTTI, containers, `std::thread`) | **full library, ported** | `CXX-FULL OK`, `CXX-THREADS OK` |
| pthreads / mutexes / futexes / condition variables | **implemented** | `THREADS OK` (4 threads, counter=4000) |
| Rust `std` (`Vec`, `String`, `HashMap`, `thread`, `fs`, `println!`) | **implemented** | `STD OK`, `make test-sdk-rust-std` |
| In-guest C compiler (TinyCC) | **implemented** | `make test-sdk-cc` on BIOS + UEFI |
| In-guest C++/Rust compiler | **absent** | — |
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

Limits: C only.  There is no in-guest C++ or Rust compiler, and no separate
guest `as`/`ld` (tcc's own linker is used).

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

* No in-guest C++ or Rust compiler (the in-guest compiler is C only).
* No dynamic linking or `dlopen` for the musl runtime.  The native ABI's
  separate `ld-ferrum`/`PT_INTERP` path is for the in-tree runtime, not for a
  musl-built DSO, and there is no `dlopen`.
* No `std::process::Command`, async I/O, networking or locale/timezone data
  for Rust `std`; no libc++ conformance claim.
* A POSIX function whose syscall is not in the translator returns `ENOSYS`.
* No package-repository integration: the SDK writes a local sysroot only.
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
