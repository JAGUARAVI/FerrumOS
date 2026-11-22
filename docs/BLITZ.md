# Blitz: a modern Rust HTML/CSS engine on FerrumOS

**Status: bounded prototype, headless only.**  This document records a pinned
[Blitz](https://github.com/dioxuslabs/blitz) build that renders a local
HTML/CSS fixture to pixels **inside FerrumOS through the Linux ABI**, plus the
host reference path and the exact blockers for a window, GPU, network and
JavaScript.  Nothing here is part of the shipped OS image or the in-tree
browser.

## Result first

| Item | Value |
| --- | --- |
| Blitz pin | `165d698c31d00b9614664dddfbb865ff030948b3` (`0.3.0-beta.4`, 2026-11-22) |
| Guest path | tiny dynamic glibc launcher → `dlopen("/disk/lib/libblitz_ferrum.so")` → `blitz_render_file` |
| Rendered fixture | `tests/blitz/fixture.html` at 640x480 |
| Guest output | `/disk/blitz/out.ppm`, 921,615-byte P6 PPM |
| Host/guest pixel hash | `aeb846fa4e3d9a6364a95f11ff870238d9ab5fa51d021aa2b7268bbae7d9d817` (identical) |
| BIOS guest render | **PASS**, 45–85 s command time under QEMU TCG (run-to-run variance) |
| UEFI guest render | **PASS**, 45–62 s command time under QEMU TCG (run-to-run variance) |
| Host reference render | **PASS**, 0.04–0.13 s, ~17.5 MiB max RSS |
| Shared object | 19,286,688 bytes, 13.55 MiB PT_LOAD span, 92 syscalls on the host trace |
| Direct low-window load | **fails** `linux: spawn error -8` (ENOEXEC) because the 12 MiB 4..16 MiB window cannot hold it |

Evidence image: [`docs/blitz-reference.png`](blitz-reference.png) (guest and
host renders are byte-identical).

Exact guest PASS lines from one `make test-blitz` run:

```
[bios] command completed in 50.4s (TCG)
[bios] host  sha256 aeb846fa4e3d9a6364a95f11ff870238d9ab5fa51d021aa2b7268bbae7d9d817
[bios] guest sha256 aeb846fa4e3d9a6364a95f11ff870238d9ab5fa51d021aa2b7268bbae7d9d817
PASS dlopen + dlsym of libblitz_ferrum.so under the FerrumOS Linux ABI
PASS Stylo CSS + Taffy flexbox + Parley text + Vello CPU paint in guest
PASS guest PPM is byte-identical to the host Blitz reference render
RESULT: PASS
```

## What was built

`third_party/blitz/` contains a small Cargo package built against the pinned
Blitz checkout:

* **`blitz-html` 0.3.0-beta.4** parses HTML with html5ever 0.40.1 / xml5ever
  0.40.0.
* **`blitz-dom` 0.3.0-beta.4** provides the DOM, Stylo 0.24 CSS cascade,
  Taffy 0.15 box layout and Parley 0.13 inline/text layout.
* **`blitz-paint` 0.3.0-beta.4** converts the paint tree to `anyrender` 0.15
  draw commands.
* **`anyrender_vello_cpu` 0.19.0** rasterises on the CPU with Vello CPU 0.4
  and `fearless_simd`; no GPU, EGL, Vulkan or wgpu.
* **DejaVu Sans** is embedded and registered as the only font family.
  `system-fonts` is disabled, so neither fontconfig nor `/usr/share/fonts`
  is touched in the guest.

The host binary writes the same PPM; the guest path uses a 16,320-byte C
launcher that `dlopen`s the Rust `cdylib` and calls its `extern "C"` entry
point.  The shared object is **not** loaded as the main executable:

* FerrumOS loads a Linux main image only in the private 4..16 MiB window
  (`LoadPolicy::FERRUM_LOW_WINDOW`, 12 MiB image cap).
* `libblitz_ferrum.so` has a 13.55 MiB PT_LOAD span and the host PIE is
  19.8 MB; `linux /disk/bin/blitz-pie ...` prints `linux: spawn error -8`.
* `dlopen` goes through glibc ld.so, which maps shared objects in the high
  arena (file-backed `mmap`, `mprotect`).  The repository's
  `make test-bash-plugins` target covers the same glibc `dlopen` mechanism for
  host ELF builtins; this test proves it for the Blitz `.so`.
* The test uses the `linux` shell command because it forwards `argv` and
  detects `PT_INTERP`; this branch's `linux-dyn` helper drops words after the
  executable path.

## Build and test

Prerequisites: Rust 1.91+ (tested with 1.100.0), host `gcc`/glibc 2.39,
QEMU 8.2, and a built FerrumOS tree (`make`/`make all`).  The first build
fetches Blitz and ~220 crates; the Cargo target directory is about 900 MB.

```sh
# Host reference render + pixel checks + PNG evidence under build/blitz/
make test-blitz-host

# Host + BIOS guest: builds the .so, injects a disposable FerrumFS image,
# boots FerrumOS, dlopens the renderer, extracts the guest PPM and compares it
# byte-for-byte with the host render.
make test-blitz

# Optional UEFI guest path
make test-blitz-uefi
```

The scripts can also be run directly, which is useful while iterating:

```sh
python3 tests/blitz/host_test.py
python3 tests/blitz/guest_test.py --mode bios
python3 tests/blitz/guest_test.py --mode both
```

`BLITZ_GUEST_TIMEOUT=1200`, `FERRUM_TEST_MEMORY=2048`,
`BLITZ_TARGET_DIR=...`, `BLITZ_SRC=...` and `BLITZ_KEEP=1` are supported.
The guest logs are left in `build/blitz/guest-{bios,uefi}.log`.

## Dependency and syscall matrix

| Layer | Crates (pinned by `Cargo.lock`) | FerrumOS requirement | Result |
| --- | --- | --- | --- |
| HTML | html5ever 0.40.1, xml5ever 0.40.0, markup5ever 0.40 | `std`, heap | works |
| CSS/DOM | blitz-dom 0.3.0-beta.4, stylo 0.24.0, selectors 0.43.0, cssparser 0.38.0 | `std`, `Mutex`, `HashMap`, damage tree | works (sequential style pass) |
| Box layout | taffy 0.15.0 (git `a3997d55`), stylo_taffy 0.3.0-beta.4 | `std` | works (flexbox fixture) |
| Text | parley 0.13.0, fontique 0.13.0, skrifa 0.49.0, icu_segmenter 2.3.0 | `std`; font data supplied by us | works (embedded DejaVu) |
| Paint | blitz-paint 0.3.0-beta.4, anyrender 0.15.0, vello_cpu 0.4.0, peniko 0.6.1, kurbo 0.13.1 | CPU, heap, SIMD | works |
| Unicode | icu_segmenter/icu_properties/icu_locale_core 2.3.0 | compiled-in data, `std` | works |
| Parallelism | rayon 1.12.0 (blitz-dom dependency) | pthread/futex | present but **not exercised** in this fixture |
| Networking | `blitz-net`/reqwest/tokio | **not built** | no HTTP/TLS |
| Window | `blitz-shell`/winit 0.31.0-beta.4/accesskit/muda/rfd | **not built** | no window |
| GPU | `anyrender_vello`/wgpu 30 | **not built** | no GPU |
| JS | `blitz-vibey-script` (Boa 0.22, optional upstream) | **not enabled** | no JS |

Host `strace -f -c` of the final 640x480 render shows 92 syscalls:
`execve`, `mmap`, `mprotect`, `munmap`, `mremap`, `brk`, `openat`, `read`,
`pread64`, `write`, `close`, `fstat`, `statx`, `access` (one ENOENT probe),
`poll`, `getrandom`, `rt_sigaction`, `sigaltstack`, `arch_prctl`,
`sched_getaffinity`, `set_tid_address`, `set_robust_list`, `gettid`, and
`rseq`.

Against FerrumOS's Linux ABI:

* `mmap` (anonymous and file-backed private, high arena), `mprotect`,
  `munmap`, `mremap`, `brk`, `openat`, `read`, `pread64`, `write`, `close`,
  `fstat`, `statx`, `access`, `poll`, `getrandom`, `rt_sigaction`,
  `sigaltstack`, `arch_prctl`, `sched_getaffinity`, `set_tid_address`,
  `set_robust_list` are implemented.
* `rseq` deliberately returns `ENOSYS`; glibc falls back and the render works.
* `clone3` is not implemented, but this workload creates no threads and
  glibc's pthread path already falls back to `clone` elsewhere.
* `dlopen`/`dlsym` run through the real glibc ld.so at
  `/disk/lib64/ld-linux-x86-64.so.2`; the test injects host glibc 2.39,
  `libm.so.6` and `libgcc_s.so.1`.
* The renderer runs as root (`uid=0`) in a normal Linux task with the full
  Linux descriptor/syscall surface.  There is no sandbox, seccomp filter or
  capability reduction.

## Blockers for going beyond headless

1. **Window and input.**  `blitz-shell` is built on winit 0.31.0-beta.4.  On
   Linux that expects X11 or Wayland plus `libxkbcommon`, a display server and
   a window manager.  The default FerrumOS image has neither; the in-tree
   `user/wayland/` is a minimal `wl_shm` compositor core, not a desktop and
   not a winit backend.  Blitz also needs a surface to present into:
   `anyrender_vello` expects wgpu/Vulkan/GL/EGL, which FerrumOS does not
   provide.  The CPU backend can paint into memory, but nothing currently
   blits that memory to the native framebuffer or a Wayland surface.
2. **GPU.**  wgpu 30 requires Vulkan, GL or EGL/GBM.  FerrumOS has a native
   DRM/KMS path, but no Vulkan/EGL stack.  The CPU backend avoids this at the
   cost of speed.
3. **Fonts.**  Blitz's `system-fonts` feature uses parley/fontique's system
   font enumeration (fontconfig on Linux) and font directories.  FerrumOS has
   no fontconfig, no font cache and no `/usr/share/fonts` in the default
   image.  The prototype embeds one DejaVu face; there are no fallbacks for
   CJK, emoji or symbol coverage, and no locale-aware family selection.
4. **Network/TLS.**  `blitz-net` uses reqwest 0.13, tokio and rustls.  The
   FerrumOS Linux ABI has IPv4 sockets but no TLS and no HTTP client wired to
   this renderer.  The fixture is local-file only and `base_url` is unset.
5. **JavaScript.**  The core Blitz crates are HTML/CSS only.  Upstream has an
   optional `blitz-vibey-script` layer using Boa 0.22; it is not enabled here.
   There is no SpiderMonkey, no JS event loop, no DOM bindings in this build.
6. **Main-image size.**  The 13.55 MiB shared object cannot be the low-window
   main executable.  `dlopen` is the workaround.  Even a hypothetical 12 MiB
   image would leave under 2 MiB of heap before the 16 MiB window end, which
   is not enough for Stylo.  A high-base ELF loader would be a kernel change,
   outside this prototype.
7. **Memory model.**  This branch is based on `8c99aee6`; on that kernel
   anonymous `mmap` is eager and capped at 256 MiB per mapping.  The 2 GiB
   guest boot and this render work.  The newer A66 demand-paging work on main
   is not part of this branch and was not measured here.
8. **Real hardware.**  All timings are QEMU TCG.  No physical x86_64 machine
   was used for this prototype.

## Validation gates

Run on the `blitz` worktree (base `8c99aee6`) with QEMU 8.2.2/TCG:

| Command | Result |
| --- | --- |
| `make test-blitz` | host PASS + BIOS guest PASS, guest PPM byte-identical to host |
| `make test-blitz-uefi` | UEFI guest PASS, same 640x480 hash |
| `make test-linux` | Linux ABI PASS and IPC PASS (0 IPC failures) |
| `make test` | 12/12 BIOS cases and 12/12 UEFI cases, no kernel/loader failures |

The Blitz target is intentionally outside `make test`; it downloads and
builds the pinned upstream dependency graph.  The four gates above do not
share state beyond `build/`.

## Integration options

| Option | What it gives | Honest assessment |
| --- | --- | --- |
| **A. Linux-ABI headless (built)** | Real Blitz HTML/CSS → PPM/PNG inside FerrumOS | Works today; useful for CSS conformance, screenshots and a future print/export path. Not interactive. |
| **B. Linux-ABI + custom FerrumOS shell** | Blitz DOM/paint in a visible window | Smallest credible next step: keep `blitz-dom`/`blitz-paint` and `anyrender_vello_cpu`, skip winit, blit the CPU buffer to the native framebuffer or a `wl_shm` buffer, feed input through `blitz-dom`'s event API. Needs framebuffer/input plumbing and a damage/scroll loop. |
| **C. Native `no_std` port** | Blitz as a native FerrumOS userland library | Not viable now. Blitz/Stylo/Taffy/Parley use `std` (`Mutex`, `HashMap`, `thread_local`, rayon), ICU data and a 13.5 MiB image; the native userland limit is 1 MiB and the kernel has no third-party crates. This would be a multi-month fork, not a port. |
| **D. WebKit/Gecko** | Full browser engine | Far larger dependency and ABI surface than Blitz; not attempted. |
| **E. Host reference** | Fast CSS/paint iteration | Already available via `make test-blitz-host`; it is not evidence that anything runs on FerrumOS by itself. |

## Explicit non-claims

* This is **not** Firefox, Zen, WebKit or Gecko, and it is **not** the in-tree
  browser.  It renders one local file and exits.
* No window, GTK, X11, Wayland desktop, winit, D-Bus, accessibility tree,
  clipboard, menus or input handling.
* No GPU, EGL, Vulkan, wgpu, dmabuf, compositing or hardware acceleration.
* No JavaScript, SpiderMonkey, Boa integration, event loop, timers, `fetch`,
  storage or DOM APIs exposed to scripts.
* No HTTP, HTTPS, TLS, cookies, redirects or sub-resource loading.
* No system fonts, font fallback, locale-specific fonts, ligatures beyond
  Parley's shaping, or emoji.
* No full CSS/DOM parity: no animations/transitions, forms, media queries
  beyond the viewport, images/SVG/WOFF (those features are disabled), tables
  beyond what the fixture exercises, or interactive scrolling.
* No sandbox, seccomp, user separation or security hardening.  The guest
  renderer is a root Linux task.
* No SMP, swap or real-hardware validation.  Demand paging was not exercised
  on this branch.

## Smallest next steps

1. **Make the pixels visible without winit.**  Add an RGBA C ABI
   (`blitz_render_rgba`) and a Linux-ABI shared-memory handoff (memfd or
   `/dev/shm`) to a native FerrumOS viewer/compositor, or a `/dev/fb0`-style
   blit path.  Keep the host PPM test as the reference.
2. **Add one local sub-resource.**  Enable `image` codecs (or `svg`/`woff`
   selectively), load a `file://` stylesheet/image through a small
   `NetProvider`, and extend the fixture.  This measures the real dependency
   cost before considering HTTP.
3. **Wire input and incremental resolve.**  Feed pointer/key events from
   evdev/virtio-input into `blitz-dom` and call `resolve` only on damage.
   Measure frame time under TCG and on real hardware.
4. **Evaluate the upstream Boa layer.**  `blitz-vibey-script` (Boa 0.22) is
   the only JS path in Blitz.  Add it behind a separate target, measure the
   .so size and compare with the native Boa 0.21.1 work; do not call it
   SpiderMonkey parity.
5. **Shrink and measure.**  `opt-level=z`, fat LTO, symbol stripping and
   feature trimming may reduce the 19.3 MB .so.  Report the new PT_LOAD span;
   do not assume it makes direct low-window loading viable.

## Reproduction notes

* `third_party/blitz/fetch.sh` clones the pinned commit into
  `build/blitz-upstream` (gitignored); `BLITZ_SRC` can point at an existing
  checkout.
* `third_party/blitz/proto/Cargo.lock` pins every crate.  Updating `PIN`
  requires regenerating the lock and re-running both host and guest tests.
* The guest test builds its own 512 MiB disk with `tools/mkdisk.py`, injects
  the launcher/.so/glibc/fixture with `hostfs`, boots BIOS or UEFI, and
  extracts the FerrumFS partition (MBR type `0x99`) to read the PPM back.
* The font is `third_party/blitz/fonts/DejaVuSans.ttf` with its Bitstream
  Vera/DejaVu licence in `DejaVuSans.LICENSE`.
