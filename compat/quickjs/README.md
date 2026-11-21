# QuickJS 2024-01-13 on FerrumOS

This directory builds a **static glibc** `qjs` and proves it runs natively
through FerrumOS's Linux x86_64 ABI.  There is no Linux kernel, VM, or
emulator inside the guest; QEMU is only the test machine.

* Upstream: <https://bellard.org/quickjs/quickjs-2024-01-13.tar.xz>
* SHA-256: `3c4bf8f895bfa54beb486c8d1218112771ecfc5ac3be1036851ef41568212e03`
* Build: host `gcc -static -O2 ... -lm -ldl -lpthread`, stripped, with
  `-DCONFIG_BIGNUM` (BigInt/BigFloat enabled)
* Measured binary: **2,272,856 bytes** (2.17 MiB), ELF 64-bit LSB executable,
  x86-64, statically linked, stripped
* Fits the 4,243,456-byte FerrumFS per-file limit and the 8 MiB
  `linux::read_vfs_file` cap.

## Build

```sh
compat/quickjs/build-qjs-static.sh          # downloads + verifies, if needed
compat/quickjs/build-qjs-static.sh --force  # rebuild
```

The tarball is cached in `compat/quickjs/download/`; the extracted tree is
`compat/quickjs/qjs-src/`; the result is `compat/quickjs/build/qjs`.  None of
those are committed (see `.gitignore`).  `qjs.c` needs the generated
`repl.c`/`qjscalc.c` blobs, so the script first builds a throwaway `qjsc`.

## Run on FerrumOS

The kernel shell has no quote parser: it splits commands on ASCII whitespace.
Therefore pass a script path normally, and keep `-e` expressions free of
spaces (or use a script file):

```text
linux /disk/bin/qjs /disk/modern.js
linux /disk/bin/qjs -e print(1+2)
```

`tests/javascript/qjs_test.py` automates the boot, injection, both commands,
assertions, and log capture.

## ES2020 job-queue note

QuickJS's `qjs.c` calls `js_std_loop()` after evaluating a `-e` expression or
a script file.  `js_std_loop` drains the promise job queue before it returns,
and in plain script mode no stdio/OS poll handler is installed, so it does
not block on stdin.  `tests/javascript/modern.js` deliberately prints
`QJS-ES2020-OK` from the last `.then()` in a promise chain: getting that line
proves microtasks actually ran, without `--std` or a `drainJobs()` extension.

## Host syscall trace (startup + script + promise drain)

`strace -f -c ./qjs modern.js` on the host shows only:

```text
read write close fstat lseek mprotect brk ioctl execve
arch_prctl set_tid_address set_robust_list prlimit64 getrandom rseq
openat readlinkat
```

FerrumOS already implemented all of those except `ioctl`; the kernel now
returns Linux-correct `ENOTTY` for `TCGETS`/`TCSETS` and reports an 80x25
`TIOCGWINSZ`, and implements `gettimeofday` for `Date`/elapsed-time code.
`rseq` and `readlinkat("/proc/self/exe")` are allowed to fail, which glibc
and QuickJS already handle.  `poll`/`ppoll` are not reached for script mode;
they become necessary for an interactive REPL or `os` module event loop.
