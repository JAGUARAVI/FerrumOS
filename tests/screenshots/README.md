# Screenshot evidence

This directory holds dated, committed frames copied from the automated QEMU
gates.  They are real framebuffer/QMP captures, not mock-ups, and every frame
is reproduced by a `make` target.

## 2026-11-24 gallery

Source tree for the original 32 frames: main `49ddb5f6` (Firefox proof
commit), rebuilt `make` output: kernel 12,518,656 bytes, `__kernel_end
0x1f50000`, `__stack_top 0x1fd0000`, BIOS and UEFI images regenerated at
13:53 UTC.  `browser-external-css` was added later on main `8f0fc560`
(kernel 12,522,752 bytes at that capture; current kernel is 12,559,616 bytes after shell UX).  All captures are
`QEMU_SLOTS=1`, QEMU TCG.  Files live in `evidence-2026-11-24/` with
`SHA256SUMS`.

| Group | Files | Gate (all PASS) |
|---|---|---|
| Browser | `browser-about`, `browser-file`, `browser-scroll`, `browser-tls`, `browser-http`, `browser-shell`, `browser-external-css`, `browser-img-*` | `make test-browser`, `test-browser-tls`, `test-browser-css`, `test-browser-img` |
| Desktop | `desktop-initial`, `desktop-cursor`, `desktop-menu`, `desktop-about`, `desktop-cheatsheet`, `desktop-sysmon`, `desktop-terminal`, `desktop-drag`, `desktop-maximize`, `desktop-snap-left`, `desktop-snap-right`, `desktop-workspace2` | `make test-desktop` |
| Wayland core | `wayland-client1`, `wayland-client2`, `wayland-subsurface`, `wayland-popup`, `wayland-viewport` | `make test-wayland` |
| Wayland native | `wayland-native`, `wayland-libwayland` | `make test-wayland-native` |
| GTK3/GTK4 | `gtk3-bios`, `gtk3-uefi`, `gtk4-bios`, `gtk4-uefi` | `make test-gtk` |
| DRM/KMS | `drm-virtio`, `drm-fallback` | `make test-drm` |
| GPU/GBM/virgl | `gpu-software`, `gpu-virgl`, `gpu-absent`, `gpu-virgl-x11` | `make test-gpu` |
| Shell UX | `desktop-terminal-prompt` | `make test-desktop` (native PTY terminal with the new prompt) |
| Firefox 160.0.1 | `firefox-blank-about`, `firefox-page-local` | `tests/firefox/firefox_test.py` (`headless`, `page`) |

The two Firefox PNGs are copies of `tests/firefox/evidence-2026-11-24/`.
`gtk3-bios`/`gtk3-uefi` and `gtk4-bios`/`gtk4-uefi` are pixel-identical because
the guest toolkit renders the same window on both firmware paths.

## 2026-11-24 browser/Wayland gallery

`evidence-2026-11-24-browser/` holds the frames from the `browser-desktop`
milestone (commit `6f6c6a05` plus the configure-relayout fix), captured with a
12,522,752-byte kernel and the Boa browser staged on FerrumFS.  The integrated
`browser-integration` tree now packs the full Boa `/bin/browser`
(5,702,448 bytes) in the embedded initrd: kernel 13,563,168 bytes,
`__kernel_end 0x2051000`, `__stack_top 0x20d1000`, PMM metadata at 80 MiB.
The same gates were re-run on that tree; these committed PNGs remain the
original milestone captures.  All captures are `QEMU_SLOTS=1`, QEMU TCG,
1024x768 framebuffer or 1280x800 compositor output; `SHA256SUMS` is in the
directory.

| Group | Files | Gate (all PASS) |
|---|---|---|
| Wayland browser | `browser-wayland`, `browser-wayland-max`, `browser-wayland-restore`, `browser-wayland-scroll` | `make test-browser-desktop` |
| Desktop launcher | `browser-launcher` | `make test-desktop` / `tests/desktop/browser_test.py` |
| Boa page engine | `browser-boa-engine` | `make test-browser-boa` |
| Web mirror | `web-wikipedia-top`, `web-wikipedia-article`, `web-wikipedia-footer`, `web-react-static-top`, `web-react-static-content` | manual probes against the local `/tmp/bd-web` mirror over guestfwd; not part of `make test` |

The web frames are **offline mirror evidence**, not a live-Internet or
modern-web claim.  Wikipedia is served from a saved `en.wikipedia.org/wiki/
Ferrum` HTML document; React is the prerendered `react.dev` HTML with its
script elements removed, because the dynamic Next.js bundle could not be
fetched/executed in time (see the probe logs and `docs/BROWSER.md`).  The
screenshots show real engine pixels, including the known partial CSS/SVG
support and the dark default background.  They are not layout or visual parity
with the sites in Chrome/Firefox.

Selected frames are also copied to `docs/` (`screenshot-browser.png`,
`screenshot-browser-tls.png`, `screenshot-desktop*.png`,
`screenshot-terminal.png`, `screenshot-wayland*.png`, `screenshot-gtk3.png`,
`screenshot-gtk4.png`, `screenshot-drm-virtio.png`,
`screenshot-drm-fallback.png`) for the README and scope documents.

## Rebuild

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make
QEMU_SLOTS=1 make test-browser
QEMU_SLOTS=1 make test-browser-boa
QEMU_SLOTS=1 make test-browser-desktop
QEMU_SLOTS=1 make test-desktop
QEMU_SLOTS=1 make test-wayland
QEMU_SLOTS=1 make test-wayland-native
QEMU_SLOTS=1 make test-gtk
QEMU_SLOTS=1 make test-drm
QEMU_SLOTS=1 make test-gpu
QEMU_SLOTS=1 make test-browser-img
python3 tests/firefox/firefox_test.py --mode bios --stage page
```

The gates write `build/*.png` next to their `.ppm`/logs.  Copying a frame
into this directory is evidence packaging only; the gate remains the source
of truth.

## Limits

QEMU TCG only, no physical hardware.  The desktop is not GNOME/KDE/Hyprland;
GTK windows are host-toolkit proofs over the shipped compositor; Firefox is
headless on a local fixture (no window, network page or Zen parity).  See
`docs/GRAPHICS.md`, `docs/DESKTOP.md`, `docs/COMPAT.md` and
`tests/firefox/README.md`.
