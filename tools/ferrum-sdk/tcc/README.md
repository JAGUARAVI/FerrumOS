# TinyCC, ported to the FerrumOS native ABI

`third_party/tinycc` is **TinyCC 0.9.28rc** (upstream commit `772dc70`),
vendored unmodified: the C sources, `include/`, `lib/`, `COPYING`,
`RELICENSING` and `VERSION`.  Upstream tests, `win32/`, `examples/` and build
artifacts are not vendored.  Size: ~2.6 MiB.

Licence: **LGPL-2.1-or-later**, with some files also available under the
permissive terms in `third_party/tinycc/RELICENSING`.  It is a separate guest
program, not linked into the kernel or into the SDK archives.

## What it is for

This is the in-guest C compiler.  It runs inside FerrumOS and turns a C source
file into a static native-ABI ELF, with no host toolchain in the path:

```
ferrum:/# run /disk/bin/tcc /disk/hello.c -o /disk/hello
ferrum:/# run /disk/hello
```

It links against the musl port (`third_party/musl`).  The output is a static
native-ABI ET_EXEC at `0x10000400000` with no interpreter and no
`PT_DYNAMIC`, and the kernel's native loader accepts and runs it.  It is
**not** the SDK subset's linker-script layout: tcc's own linker emits musl's
multi-LOAD layout (four PT_LOADs, the ELF header mapped, `_start` inside
`.text.start`), so `tools/ferrum-sdk/elfguard.py` and
`user/validate.sh --mode static` reject the file even though it executes.
The strict two-page-aligned-LOAD image remains the host clang/`ferrum.ld`
path; `make test-sdk-cc` proves guest compilation and execution, not that
strict layout.  The compiler image itself is a two-LOAD ET_EXEC at the same
base, but it also carries musl's weak `_DYNAMIC` and `__ferrum_tls_desc`
undefined symbol entries, so the same two validators reject it too.  The
kernel native loader ignores symbol tables and runs both images.

## The port

The vendored tree stays pristine.  `build-guest-tcc.sh` copies it into
`tools/ferrum-sdk/build/tcc/src` and applies exactly two edits:

1. `x86_64-link.c`: `ELF_START_ADDR` is `0x10000400000` (the native image
   base) instead of Linux's `0x400000`.
2. `libtcc.c`: `tcc_new()` defaults to static linking.  This runtime has no
   dynamic loader for a musl-built image, so every output is static.

`config.h` (this directory) is the rest of the configuration: sysroot at
`/disk/lib/tcc`, no `dlopen`, no bounds checking/backtraces, predefined
macros compiled in (`CONFIG_TCC_PREDEFS`).

`build-guest-tcc.sh` also assembles the sysroot a compiled program links
against: `crt1.o` (the musl port's startup), empty `crti.o`/`crtn.o`, the
musl `libc.a` and header tree, and `libtcc1.a`.  The guest sysroot path is
`/disk/lib/tcc`; `/disk/sdkcc` is only the test's source/output directory.

The default `make image` does **not** include the compiler.  `make sdk-tcc`
builds the bundle under `tools/ferrum-sdk/build/tcc/`, and
`tests/sdk/cc_guest.py` injects it into a disposable FFS2 image at
`/bin/tcc` (guest `/disk/bin/tcc`) for the gate.  Shipping it in the normal
image needs an explicit staging step; there is no Makefile target for that
yet.

## Limits

This is a C compiler.  C++ (libc++), Rust `std` and dynamic linking are built
on the host side of the SDK, not in the guest.  The guest compiler is a
compiler and linker, not an assembler-only `as`/`ld` pair: `-c` and
multi-file links work, but there is no separate guest `as`/`ld`.
