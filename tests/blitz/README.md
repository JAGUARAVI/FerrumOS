# Blitz prototype tests

These tests exercise the pinned Blitz HTML/CSS renderer described in
[`docs/BLITZ.md`](../../docs/BLITZ.md).  They are not part of `make test`:
the first run downloads Blitz and its Rust dependency graph.

```sh
make test-blitz-host   # host Blitz -> PPM/PNG + pixel checks (fast after build)
make test-blitz        # host + BIOS guest through the Linux ABI
make test-blitz-uefi   # optional UEFI guest
```

`fixture.html` deliberately exercises an ID selector, a class selector,
flexbox row with `gap`, fixed sizes, padding, borders, `box-sizing`,
font-size/line-height and text shaping.  The checks assert solid-region colours
and colour areas, plus white text ink in the banner (proof that Parley/skrifa
actually rasterised glyphs), rather than fragile antialiased glyph pixels.

`host_test.py` builds the host binary and writes evidence to
`build/blitz/reference.{ppm,png}`.  `guest_test.py` additionally builds the
`cdylib`, injects it with a tiny glibc `dlopen` launcher plus host
`libc`/`libm`/`libgcc_s`/`ld.so` into a disposable FerrumFS image, boots BIOS
or UEFI, runs:

```
linux /disk/bin/blitz-launch /disk/lib/libblitz_ferrum.so \
    /disk/blitz/fixture.html /disk/blitz/out.ppm 640 480
```

extracts `/blitz/out.ppm` from the MBR type `0x99` FerrumFS partition, and
requires it to be byte-identical to the host render.  Logs and PNGs are left
in `build/blitz/`.

Useful environment variables: `BLITZ_GUEST_TIMEOUT` (default 900 s),
`FERRUM_TEST_MEMORY` (default 2048 MiB), `BLITZ_TARGET_DIR`, `BLITZ_SRC`,
`BLITZ_KEEP=1` (keep the temporary disk), `FERRUM_STREAM=1` (stream serial).
