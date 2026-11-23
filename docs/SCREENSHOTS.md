# Screenshot gallery

These are real QEMU framebuffer captures from the automated gates in this
tree. Commands and evidence logs are listed with each image; no image is a
mock-up. The VM is QEMU TCG (the workspace has no `/dev/kvm`).

## Boot and legacy desktop

![FerrumOS boot](screenshot.png)

*BIOS boot: kernel banner, PMM heap, VFS, ACPI, timer and scheduler. `make
screenshot` / `make test-bios`.*

![Legacy FerrumOS desktop](screenshot-gui.png)

*The original ring-3 framebuffer desktop (`gui`), UEFI 1280x800, after `help`
and `run /bin/hello`. `make test-gui-uefi`; BIOS shot is
[screenshot-gui-bios.png](screenshot-gui-bios.png).*

## Native Wayland desktop

![Native Wayland desktop](screenshot-desktop.png)

*`make test-desktop`: native `wl_shm`/xdg-shell toolkit and shell, panel,
clock, launcher, taskbar, live Text/Clock windows, focus/raise/drag and
keyboard input. BIOS q35 + virtio-gpu/tablet; no GPU/EGL or GTK.*

![About window](screenshot-desktop-about.png)

*About window from the same run: native ABI, xdg-shell+wl_shm, CPU composite,
display/tasks/memory/uptime/clock, and the explicit no-GPU/EGL/clipboard/X11
limitation.*

![Maximized native desktop](screenshot-desktop-maximize.png)

*Meta+M maximize/unmaximize and shm resize path, captured by
`make test-desktop`.*

![Native Wayland compositor client](screenshot-wayland-native.png)

*The minimal native compositor serving the native Rust wire client
(`make test-wayland-native`). It also serves a real Linux-ABI
`libwayland-client`; it is not Weston/Sway/Hyprland.*

## Browser

![Browser HTTP page](screenshot-browser.png)

*In-tree native browser after a real HTTP GET (`make test-browser`).*

![Browser HTTPS page](screenshot-browser-tls.png)

*HTTPS through the vendored native `no_std` rustls stack with WebPKI roots
(`make test-browser-tls`). Certificate failures, expiry and downgrade refusal
are tested; this is not an independent security audit.*

![Blitz reference render](blitz-reference.png)

*Blitz/Chromium-style reference renderer, pinned as a headless **Linux-ABI**
comparison only. It is not linked into the shipping native browser; the native
engine is `user/browser/`.*

## Reproduce

```sh
make test-bios            # boot screenshot + serial suite
make test-gui-uefi        # legacy desktop
make test-desktop         # native Wayland desktop
make test-wayland-native  # compositor + native/libwayland clients
make test-browser         # HTTP page
make test-browser-tls     # HTTPS page
make test-blitz           # Linux-ABI reference render
```

Fresh images and logs are written under `build/`; the committed PNGs are the
reviewed evidence frames.

## GTK3/GTK4 on the shipped compositor

Real host GTK3 and GTK4 windows rendered on BIOS and UEFI through the shipped
`user/wayland` compositor (no fixture patch): 480x240 cairo surfaces, XKB_V1
64,756-byte keymap, `wl_data_device_manager` v3 and `wl_shm_pool.resize`.

![GTK3](screenshot-gtk3.png)
![GTK4](screenshot-gtk4.png)

Reproduce: `make test-gtk`. This proves toolkit windows, not Firefox/WebKit,
X11, D-Bus/portals or EGL/GBM.

## Wayland subcompositors

`wl_subcompositor`/`wl_subsurface` composite 64x64 shm children over a
640x480 parent with sync/desync, stack ordering and destroy. The same test now
also proves real clipboard and drag-and-drop payloads.

![Wayland subsurface](screenshot-wayland-subsurface.png)

Reproduce: `make test-wayland`.

## Real PTY terminal

The Nocturne terminal is a real PTY, not a text widget: `sh -i` runs on
`/dev/pts/N` with its own session and controlling terminal, output is parsed
by a bounded VT100/xterm subset, and `echo termok` is a real child command.

![Real PTY terminal](screenshot-terminal.png)

Reproduce: `make test-desktop`.
