# QuickJS on FerrumOS

`qjs_test.py` injects a static glibc QuickJS 2024-01-13 `qjs` plus
`modern.js` into a temporary FerrumFS image, boots the BIOS FerrumOS image
under QEMU TCG, and runs both commands through the native Linux x86_64 ABI:

```text
linux /disk/bin/qjs /disk/modern.js
linux /disk/bin/qjs -e print(1+2)
```

The kernel shell has no quote parser (`kernel/src/shell.rs` splits on ASCII
whitespace), so the `-e` argument is written without POSIX quotes.  qjs
receives the same single argv word `print(1+2)`.

Run:

```sh
make                                      # build the BIOS image first
python3 tests/javascript/qjs_test.py      # builds qjs on demand
```

Artifacts:

* binary: `compat/quickjs/build/qjs`, **2,272,856 bytes** stripped, static
  glibc ELF64 (`file`: `ELF 64-bit LSB executable, x86-64, statically
  linked, stripped`)
* serial log: `build/js-quickjs.log`

## Observed FerrumOS output

```text
ferrum:/# linux /disk/bin/qjs /disk/modern.js
linux: pid 2 started (/disk/bin/qjs)
ES2020 class 42
ES2020 arrow 42
ES2020 template hello FerrumOS 42
ES2020 destructuring 1 2 3 10 [3,4,5]
ES2020 spread 1,2,3,4
ES2020 map 3 a,b,c
ES2020 set 3 1,2,3
ES2020 typedarray 16777216 7 9
ES2020 bigint 18446744073709551616 9007199254740993 18446744073709551617
ES2020 regexp abc 123 true
ES2020 json {"a":1,"b":[2,3]} 3
ES2020 optional null 7
ES2020 nullish 0 5
ES2020 generator 1,2,4
ES2020 promise microtask 42
QJS-ES2020-OK
linux: pid 2 exited (0)
ferrum:/# linux /disk/bin/qjs -e print(1+2)
linux: pid 2 started (/disk/bin/qjs)
3
linux: pid 2 exited (0)
```

`QJS-ES2020-OK` is printed from the last `.then()` of a promise chain.  qjs
calls `js_std_loop()` after the script, which drains pending jobs in plain
script mode, so the marker is proof that microtasks ran; no `--std` or
custom `drainJobs` hook is needed.

The 16 MiB `ArrayBuffer` line also proves QuickJS can allocate beyond the
free part of the 4..16 MiB low window: glibc's malloc falls back to
`mmap`, which FerrumOS serves from the high arena above 4 GiB.

## Syscalls

Host reference trace (`strace -f -c ./qjs modern.js`) needs only:

| syscall | FerrumOS status |
|---|---|
| `read`, `write`, `close`, `openat`, `fstat`, `lseek` | already implemented |
| `brk`, `mprotect`, `mmap` | already implemented (qjs uses brk) |
| `arch_prctl`, `set_tid_address`, `set_robust_list`, `prlimit64` | already implemented |
| `getrandom` | already implemented |
| `ioctl(TCGETS)` | **added**: returns `ENOTTY` like a real non-tty, plus `TIOCGWINSZ` 80x25 |
| `gettimeofday` | **added**: uptime-based, for `Date`/elapsed-time code |
| `rseq` | left `ENOSYS`; glibc falls back correctly |
| `readlinkat("/proc/self/exe")` | returns `ENOENT`; glibc/qjs tolerate it |
| `execve` | only the host shell invocation, irrelevant inside the guest |

`poll`/`ppoll`, `getdents64`, `readlink`, `clone3` and `rseq` are not needed
for non-interactive script execution.  They become relevant for an
interactive REPL, `os` std modules, directory enumeration, or multithreading.

Kernel changes are in `kernel/src/linux.rs`.  The only out-of-scope change
needed to make command arguments reach qjs is two lines in
`kernel/src/shell.rs`: `linux_run` now passes `&args[1..n]` to
`linux::spawn`, and `spawn` builds argv from those words instead of only the
executable path.  `make test-linux` still passes.

## What is still missing to embed QuickJS in the in-tree browser

This test proves the engine runs as a **Linux ABI process**.  The in-tree
browser is a freestanding native FerrumOS ELF and does not embed QuickJS.

1. **Userland heap allocator.**  QuickJS needs `js_malloc`/`js_realloc`/
   `js_free`; the browser uses fixed static arenas and has no general heap.
   `user/userlib.rs` already exposes native `brk` and `mmap`, so a small
   dlmalloc-style allocator can be built, then passed through `JSRuntime`'s
   `JSMallocFunctions`.
2. **libc/math/time shims.**  QuickJS core needs `memcpy`/`memset`/`strlen`,
   `snprintf`, `strtod`, `isnan`/`isfinite`/`signbit`, `floor`/`ceil`/
   `fmod`/`pow`/`sqrt`, `setjmp`/`longjmp`-style error unwinding (or the
   `JS_NewRuntime2` custom hooks plus a compiler that does not assume libc),
   and time/clock functions.  `quickjs-libc.c` and the `std`/`os` modules
   assume POSIX file/process APIs and should be excluded; the browser would
   provide its own host functions.
3. **Move the browser out of the 4 MiB kernel-embedded initrd.**  The
   browser is currently in `build/initrd.img` (1.35 MiB, browser ELF 760 KiB),
   embedded with `include_bytes!`.  Adding a ~2.27 MiB QuickJS would push the
   kernel image past the hard `__stack_top <= 0x400000` limit.  Browser assets
   must move to FerrumFS and be loaded at runtime.
4. **Raise the 1 MiB native user-ELF cap.**  `user/validate.sh` rejects any
   user ELF over 1 MiB; the browser is already 760 KiB before QuickJS.  A
   statically linked native browser + QuickJS core will exceed this.  Either
   raise the cap deliberately (with kernel memory/stack checks) or load the
   engine as a separate mapped blob.
5. **DOM/event-loop bindings.**  QuickJS provides no DOM.  Embedding needs
   `JS_NewCFunction`/`JS_NewClass` bindings for `document`, elements,
   `window`, timers and events, plus a real event loop driven by
   `JS_ExecutePendingJob` and browser input/resource events.  The current
   `user/browser/js.rs` is a separate zero-allocation ES5-subset interpreter;
   replacing it is a browser project, not a drop-in link.

QuickJS 2024-01-13 also has no `Intl` (host `typeof Intl === "undefined"`),
so locale-sensitive pages need host bindings or a different engine build.
