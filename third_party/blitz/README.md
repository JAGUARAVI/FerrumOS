# Blitz (pinned upstream, prototype only)

This directory is an experiment, not part of the FerrumOS image or the
in-tree browser.  It pins [dioxuslabs/blitz](https://github.com/dioxuslabs/blitz)
and builds a **headless** HTML/CSS renderer from three Blitz pieces:

| Blitz crate | Role |
| --- | --- |
| `blitz-html` | HTML/XHTML parsing (html5ever 0.40 / xml5ever 0.40) |
| `blitz-dom` | DOM, Stylo CSS 0.24, Taffy 0.15 layout, Parley 0.13 text |
| `blitz-paint` | paint-tree to `anyrender` 0.15 draw commands |
| `anyrender_vello_cpu` | CPU rasterisation (Vello CPU 0.4, `fearless_simd`) |

No `blitz-shell`, `winit`, `wgpu`, `blitz-net`, `reqwest` or GPU backend is
built.  The result is a local-file renderer, not a browser.

## Pin

`PIN` records the exact commit.  `fetch.sh` checks out that commit into
`build/blitz-upstream` (gitignored); the Cargo path dependencies in `proto/`
point there.  Network is needed once to fetch Blitz and the crates.io/git
dependency graph.

```sh
./third_party/blitz/fetch.sh
make test-blitz-host     # host reference render + pixel checks
make test-blitz          # host + BIOS guest through the FerrumOS Linux ABI
make test-blitz-uefi     # optional UEFI guest run
```

See [`docs/BROWSER.md`](../../docs/BROWSER.md) for measured results, the dependency
and syscall matrix, blockers and non-claims.

## Files

* `PIN` – repository, commit, version, date.
* `fetch.sh` – idempotent pinned checkout.
* `proto/` – host binary `blitz-ferrum` and the `libblitz_ferrum.so` C ABI.
* `launcher.c` – tiny dynamic glibc `dlopen` launcher for the Linux ABI.
* `fonts/DejaVuSans.ttf` – embedded fixture font (Bitstream Vera/DejaVu
  licence in `fonts/DejaVuSans.LICENSE`).  System font discovery is disabled.

## Licences

The pinned source is dual MIT/Apache-2.0; `stylo_taffy` is additionally
MPL-2.0.  The font is under the Bitstream Vera licence.  Nothing from Blitz is
vendored into this repository; `fetch.sh` retrieves the pinned tree.
