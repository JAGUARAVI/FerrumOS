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
