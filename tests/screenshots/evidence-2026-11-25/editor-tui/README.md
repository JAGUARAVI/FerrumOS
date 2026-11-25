# Native editor in the Wayland terminal — 25 Nov 2026

Real QMP framebuffer captures of the shipped `/bin/edit` running inside
Ferrum Terminal on the native FerrumOS Wayland desktop (not a mock or a
serial-console rendering).

- `edit-tui-wayland.png` — full 1280x800 desktop.
- `edit-tui-wayland-window.png` — 1072x692 close-up.

The capture shows `/disk/demo.rs` with line numbers, a reverse-video marked
selection on lines 1-8, cursor at line 9/column 13, the `Mark` status, and both
shortcut bars. It was driven through the real desktop PTY with QMP keyboard
events; `Insert` toggles the mark because the terminal drops Alt/Meta keys
before the PTY. TERM=dumb uses single-parameter CSI, reverse/bold, and reserves
two rows for the status/shortcut bars.

QEMU TCG only. This is not GNU nano parity; see docs/USERLAND.md for the
one-buffer, no-syntax-highlighting/mouse/atomic-save limits.
