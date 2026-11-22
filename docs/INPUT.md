# Pointer input

FerrumOS has two independent pointer paths.  They produce different event
kinds in the kernel and behave differently under QEMU, so a test or a user
needs to know which one is active.

## Summary

| Path | Device | Kernel event | Coordinates | Host pointer grab |
|------|--------|--------------|-------------|-------------------|
| PS/2 mouse | `-M q35` i8042 aux port | `EV_MOUSE` (kind 2) | relative `dx`,`dy` | yes (GUI builds) |
| virtio tablet | `-device virtio-tablet-pci` | `EV_MOUSE_ABS` (kind 3) | absolute framebuffer pixels | no |

Both end up in the same per-task input queue (`kernel/src/input.rs`,
`SYS_INPUT`) and both are consumed by the desktop (`user/gui/wm.rs`) and the
browser (`user/browser/app.rs`).  The desktop and browser clamp absolute
coordinates against `gfx::width()`/`gfx::height()` and treat relative
coordinates as deltas, so the kernel must emit the right kind.

## PS/2 relative path

The PS/2 mouse is initialised by `kernel/src/mouse.rs` (IRQ 12, three-byte
packets) and pushed as `InputEvent::mouse(dx, dy, buttons)`:

* `EV_MOUSE` (`kind == 2`).
* `dx`/`dy` are deltas.  The PS/2 packet's Y axis is positive **up**; the
  GUI/browser subtract `dy` from their screen Y (`cy -= dy`) while `dx` is
  added.
* A packet with zero motion is still delivered when the button mask changed,
  otherwise a click or release with no movement would be lost.

On a graphical QEMU (GTK/SDL), the host pointer is captured by the guest.
The user must click into the window to grab it and press **Ctrl+Alt+G** to
release the grab.  Without the grab, host motion does not become guest PS/2
packets, which is why a headless harness cannot simply move the pointer for a
desktop session unless it sends monitor `mouse_move` commands.

The relative fallback in `tests/browser/browser_test.py` uses exactly the HMP
commands QEMU has always provided:

```
mouse_move DX DY
mouse_button 1
mouse_button 0
```

`mouse_move` is always relative (QEMU's `hmp_mouse_move` calls
`qemu_input_queue_rel`, even when an absolute device is present), and
`mouse_button 1`/`0` drives the left button.  QEMU's relative Y axis is
positive **down**, so positive `DY` moves the guest pointer down; the PS/2
driver turns that into an up-positive `dy` in the kernel event and the
GUI/browser subtract it.  The test moves in small steps and checks the drawn
cursor after each batch, because the relative path can drift or be clamped at
a screen edge.

## virtio-tablet absolute path

The driver is `kernel/src/virtio_input.rs`: a polled virtio 1.0 PCI driver for
QEMU's `virtio-tablet-pci` (`1AF4:1052`, legacy id `1AF4:1012`).  It uses
event queue 0 and is drained from the PIT handler at 1 kHz; it does not use
interrupts or MSI-X.

The tablet reports Linux input events:

* `EV_ABS`/`ABS_X` and `EV_ABS`/`ABS_Y`: absolute values in `0..32767`.
* `EV_KEY`/`BTN_LEFT` (0x110), `BTN_RIGHT` (0x111), `BTN_MIDDLE` (0x112):
  button state, value 0 or 1.
* `EV_SYN`/`SYN_REPORT`: end of one report.

The kernel accumulates the last absolute position and button mask and, at
each `SYN_REPORT` that follows any ABS event, pushes

```
InputEvent::mouse_abs(x, y, buttons)   // kind == EV_MOUSE_ABS (3)
```

where `x`/`y` are **framebuffer pixels**:

```
x = ABS_X * (fb_width  - 1) / 32767
y = ABS_Y * (fb_height - 1) / 32767
```

The framebuffer size comes from `console::fb_geometry()`; it is not
`console::dims()`, which is the text grid in character cells (for example
128x48).  Using the text grid would clamp every absolute report near the
top-left corner.  The GUI and browser already expect pixel coordinates in
`EV_MOUSE_ABS`, so no userland change is needed.

No pointer grab is required: the tablet's coordinates are sent by the host
display (or by QEMU's monitor/QMP) directly.  This is why the browser test
prefers it.

### QEMU monitor commands used by the test

QEMU 8.2's **HMP** monitor does not have `input-send-event`; it is a QMP-only
command.  `tests/browser/browser_test.py` therefore starts QEMU with both
monitors:

```
-monitor unix:<dir>/monitor.sock,server=on,wait=off
-qmp     unix:<dir>/qmp.sock,server=on,wait=off
```

The HMP socket is used for screenshots, `sendkey`, and the relative fallback.
The QMP socket is used for absolute events.

Detect the tablet and make it the active button handler (the index is the
number printed by `info mice`):

```
info mice
#   Mouse #2: QEMU PS/2 Mouse
# * Mouse #3: QEMU Virtio Tablet (absolute)
mouse_set 3
```

QMP handshake and an absolute move to framebuffer pixel `(px, py)` on a
`1024x768` screen:

```
{"execute":"qmp_capabilities"}

{"execute":"input-send-event","arguments":{"events":[
  {"type":"abs","data":{"axis":"x","value":3908}},
  {"type":"abs","data":{"axis":"y","value":11834}}
]}}
```

The values are scaled by the test helper:

```
ax = round(px * 32767 / (width  - 1))
ay = round(py * 32767 / (height - 1))
```

For `(122, 277)` on `1024x768` this is `(3908, 11834)`.  A left click is an
explicit button pair, sent with the same absolute position so the press can
never land at a stale location:

```
{"execute":"input-send-event","arguments":{"events":[
  {"type":"abs","data":{"axis":"x","value":3908}},
  {"type":"abs","data":{"axis":"y","value":11834}},
  {"type":"btn","data":{"button":"left","down":true}}
]}}

{"execute":"input-send-event","arguments":{"events":[
  {"type":"abs","data":{"axis":"x","value":3908}},
  {"type":"abs","data":{"axis":"y","value":11834}},
  {"type":"btn","data":{"button":"left","down":false}}
]}}
```

A `device` (or `head`) argument to `input-send-event` selects a QemuConsole,
not an input device.  Omitting it lets QEMU route ABS to the only
absolute-capable handler (the tablet).  Button events are routed to the first
handler whose mask includes `BTN`; `mouse_set <tablet>` (or the tablet's
`DRIVER_OK` activation) keeps that handler ahead of the legacy PS/2 mouse.

The test verifies the result with the same cursor search used by the relative
path:

```
screendump /path/to/shot.ppm
```

The cursor is drawn as a 12x19 white arrow at the framebuffer coordinates
reported by the tablet.  The helper accepts the click only when the cursor
cluster is within 10 pixels of the requested point; it then waits for the
browser's serial `[browser] ...` navigation line before continuing.

The remaining input-related monitor commands in the browser test are:

```
sendkey pgdn          # scroll the page
sendkey home          # scroll back to the top
mouse_move DX DY      # relative fallback only
mouse_button 1        # left down, relative fallback only
mouse_button 0        # left up, relative fallback only
quit                  # stop the VM at the end
```

`input-send-event` is QMP-only in QEMU 8.2; the union shown above matches that
version's QAPI schema, while `mouse_set` is an HMP command.  The test falls
back to `mouse_move`/`mouse_button` when `info mice` does not show a virtio
tablet.

## Driver implementation notes

Two details in `kernel/src/virtio_input.rs` matter when debugging this path:

1. **Queue enable ordering.**  Modern virtio-pci latches the descriptor,
   available and used ring addresses when `queue_enable` is written.  The
   driver writes `desc`/`avail`/`used` first, then `queue_enable = 1`,
   then `DRIVER_OK` and the queue notification.  Programming the addresses
   after `queue_enable` (as an earlier version did) makes QEMU 8.2 use ring
   address 0, so the device is active but never delivers an event.
2. **Report-based state.**  ABS values are cached until `SYN_REPORT`; button
   transitions without motion are also reported at the next SYN.  The
   browser therefore sees a complete position+button report even when QMP
   queues the whole `input-send-event` list in one virtqueue notification.
3. **High 64-bit BARs.**  QEMU can place the virtio common/notify/ISR
   capabilities in a 64-bit BAR4 around 14 TiB, outside the 8 GiB identity
   map and the 64 GiB RAM ceiling.  `cap_base()` resolves every BAR through
   `bar_addr()`, which lazily maps a high BAR into the kernel-only PCD/NX
   window at `0xFFFF_C400_0100_0000` (PML4[392], after virtio-gpu's first
   16 MiB), caches the BAR mapping and flushes the TLB.  Rejecting BARs above
   `PHYS_MAX` made the tablet silently disappear and the desktop fall back to
   the relative PS/2 mouse.

The PIT poll loop also refills the available ring after each used element, so
the tablet keeps working without interrupts.  There is no separate
`EV_MOUSE_ABS` queue: both pointer kinds share `input::push_event`.
