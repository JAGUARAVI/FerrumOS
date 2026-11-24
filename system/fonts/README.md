# FerrumOS system fonts

This directory is the source of truth for the font families shipped with
FerrumOS.  Everything here is permissively licensed and is copied into guest
images under `/disk/fonts` (fontconfig also accepts `/fonts`).

## Bitmap console/native face

`kernel/src/font.rs` is generated from `spleen-8x16-ibm-437.bdf` by
`tools/font2rs.py`.  The kernel framebuffer console, the native desktop
toolkit, the native browser and the older native GUI all share that 8x16 CP437
table.  The extra Spleen sizes are available for future console/terminal font
selection and for image builders that want a larger bitmap face.

Spleen is Copyright (c) 2018-2026 Frederic Cambus and is distributed under the
BSD 2-Clause license.  The full text is in `licenses/Spleen-LICENSE.txt`.

## Scalable families

The following TrueType faces are shipped for fontconfig, GTK, Pango and
Firefox/GDK:

| Family | Files | License |
|---|---|---|
| DejaVu Sans | `DejaVuSans.ttf`, `DejaVuSans-Bold.ttf` | Bitstream Vera / DejaVu |
| DejaVu Serif | `DejaVuSerif.ttf`, `DejaVuSerif-Bold.ttf` | Bitstream Vera / DejaVu |
| DejaVu Sans Mono | `DejaVuSansMono*.ttf` | Bitstream Vera / DejaVu |
| Noto Sans Mono | `NotoSansMono-{Regular,Bold}.ttf` | SIL Open Font License 1.1 |
| Noto Mono | `NotoMono-Regular.ttf` | SIL Open Font License 1.1 |
| Droid Sans Fallback | `DroidSansFallbackFull.ttf` | Apache License 2.0 |

`fonts.conf` maps the generic families:

* `sans-serif` / `system-ui` → DejaVu Sans
* `serif` → DejaVu Serif
* `monospace` / `mono` → DejaVu Sans Mono (fallback Noto Sans Mono)
* `Droid Sans Fallback` supplies the CJK fallback.

The guest image builders set `FONTCONFIG_FILE=/disk/etc/fonts.conf`.  The GTK
test has its own `/etc/fonts/fonts.conf` that points at `/fonts`; both include
the same alias policy.

## Adding or changing a font

1. Drop the permissively licensed file here and add its complete license text
   under `licenses/`.  Do not remove copyright/license notices.
2. If it is a new generic family, add a preference to `fonts.conf`.
3. For the bitmap console face, run:

   ```sh
   python3 tools/font2rs.py \
     --font system/fonts/spleen-8x16-ibm-437.bdf \
     --out kernel/src/font.rs
   ```

   `tools/font2rs.py --check` must stay clean.
4. Rebuild userland and the kernel after `kernel/src/font.rs` changes:

   ```sh
   ./user/build.sh
   rm -f build/initrd.img build/kernel.bin
   make
   ```

5. Run `make test-fonts`, then the browser/desktop/GTK gates relevant to the
   changed renderer.

## Licensing note

The fonts are not GPL-encumbered: the previous kernel console table was
generated from the GPL `kbd` default 8x16 PSF and has been replaced by Spleen's
BSD-2-Clause bitmap data.  Each TTF retains its own permissive notice; none of
them is relicensed by FerrumOS's MIT grant.
