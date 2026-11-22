# devtmpfs and Linux evdev input

Status: bounded M1 implementation, tested on QEMU (BIOS, TCG).  It is the
foundation for an input stack, **not** a libinput/Wayland/DRM milestone.

## `/dev` layout

`/dev` is a synthetic devtmpfs instance created during `vfs::init`.  The mount
table lists it (`mount` prints `devtmpfs on /dev`), but path matching skips the
block-filesystem dispatcher: the nodes are ordinary VFS nodes carrying a
device-table id in `Node::dev`.  Device nodes cannot be created, renamed,
unlinked or truncated through the VFS, and no FAT32/FerrumFS/FFS2 volume can
contain one.

| Path | major:minor | mode | behaviour |
| --- | --- | --- | --- |
| `/dev/null` | 1:3 | 0666 | read EOF; write discards; lseek 0; poll readable+writable |
| `/dev/zero` | 1:5 | 0666 | read zeros (1 MiB/call bound); write discards |
| `/dev/full` | 1:7 | 0666 | read zeros; write `ENOSPC` |
| `/dev/random` | 1:8 | 0666 | read K-20 ChaCha20 CSPRNG; write `EACCES` |
| `/dev/urandom` | 1:9 | 0666 | same generator; write `EACCES` |
| `/dev/tty` | 5:0 | 0666 | `open` returns `ENXIO` (no controlling terminal yet) |
| `/dev/console` | 5:1 | 0666 | write to serial console; read raw keyboard bytes (no line discipline) |
| `/dev/ptmx` | 5:2 | 0666 | existing PTY master allocator (unchanged path) |
| `/dev/pts/ptmx` | 5:2 | 0666 | alias of `/dev/ptmx` |
| `/dev/pts/N` | 136:N | 0666 | existing PTY slave, dynamic path only |
| `/dev/input/eventN` | 13:64+N | 0666 | Linux evdev (see below) |

`stat`/`fstat`/`statx` report `S_IFCHR`, mode `020666` (evdev included) and the
real encoded `st_rdev`.  `readdir` reports `DT_CHR` for devices and `DT_DIR`
for `/dev`, `/dev/input`, `/dev/pts`.

Errors are explicit:

* unknown path under `/dev`: `ENOENT` (Linux name lookup behaviour);
* `/dev/tty` without a controlling terminal: `ENXIO`;
* write to `/dev/random` or `/dev/urandom`: `EACCES`;
* read on an `O_WRONLY` description or write on `O_RDONLY`: `EBADF`;
* `lseek` on evdev/console: `ESPIPE`; null/zero/full/random accept lseek and
  return 0 (Linux `null_lseek`/`noop_llseek` behaviour);
* the native FerrumOS ABI returns `ENODEV` if it tries to `open` a device node;
  only the Linux ABI has a character-device description (`FD_DEV`).

`FIONREAD` is 0 for the byte-sink devices and the number of pending bytes for
evdev.  `O_NONBLOCK` is honoured by evdev and console reads.  A blocking
evdev/console read is bounded at 60 s (like the pipe and poll paths) and
returns `EAGAIN` rather than hanging the BSP forever.

## evdev devices

| Node | Name | Bus | Capabilities |
| --- | --- | --- | --- |
| `event0` | FerrumOS PS/2 Keyboard | i8042 0x11 | `EV_SYN`, `EV_KEY` (PC keycodes 1..127) |
| `event1` | FerrumOS PS/2 Mouse | i8042 0x11 | `EV_SYN`, `EV_KEY` (BTN_LEFT/RIGHT/MIDDLE), `EV_REL` X/Y |
| `event2` | QEMU Virtio Tablet | virtio 0x06 | `EV_SYN`, `EV_KEY` BTN_*, `EV_REL`, `EV_ABS` X/Y (0..32767) |
| `event3` | FerrumOS USB HID Keyboard | USB 0x03 | `EV_SYN`, `EV_KEY` |
| `event4` | FerrumOS USB HID Pointer | USB 0x03 | `EV_SYN`, `EV_KEY` BTN_*, `EV_REL` |
| `event5` | FerrumOS USB HID Tablet | USB 0x03 | `EV_SYN`, `EV_KEY` BTN_*, `EV_ABS` X/Y |

`event0`/`event1` are always present.  `event2` appears only when
`virtio-tablet-pci` (or another virtio input device) was initialised.
`event3`/`event4`/`event5` appear only when the corresponding USB HID
interface (keyboard, mouse or absolute tablet) was enumerated before the VFS
came up.  Numbers are stable per class; there is no hotplug daemon, so plugging
a USB keyboard after boot does not create a node.

The event format is the Linux x86_64 `struct input_event` (24 bytes):
`timeval` from `CLOCK_REALTIME` (CMOS base advanced by the PIT), `__u16 type`,
`__u16 code`, `__s32 value`.  Drivers emit `EV_SYN/SYN_REPORT` at the same
boundaries as the Linux input core (per PS/2 packet, per HID report, per
virtio SYN).  Absolute HID/virtio coordinates are reported in the 0..32767
range advertised by `EVIOCGABS`.

Implemented ioctls:

* `EVIOCGVERSION` (1.0.1), `EVIOCGID`, `EVIOCGNAME`;
* `EVIOCGBIT(0)` event-type bitmap, `EVIOCGBIT(EV_KEY/EV_REL/EV_ABS)`
  capability bitmaps;
* `EVIOCGABS(ABS_X/ABS_Y)` 24-byte `input_absinfo`;
* `EVIOCGPHYS`/`EVIOCGUNIQ` empty strings, `EVIOCGPROP`/`EVIOCGKEY` zero
  bitmaps (there is no sticky-key tracking).

Not implemented: `EVIOCGRAB`/`EVIOCREVOKE`, `EVIOCSCLOCKID`, `EVIOCRMFF`,
force-feedback, `ABS_MT_*` (no MT protocol B slots; libinput multi-touch is
therefore absent), LED/SW state, `SYN_DROPPED` on queue overrun.

## Event queues and multiple opens

Each device owns a 64-event ring (heap, allocated by `evdev::init`) and a
monotonic sequence counter.  An open file description stores the next sequence
number in its shared offset, so:

* two independent `open`s each see every event that arrives after their own
  `open`, without stealing events from each other;
* `dup`/`dup2`/`fork` share the description and therefore the cursor;
* a reader that falls more than 64 events behind silently skips the
  overwritten prefix (a future `SYN_DROPPED` marker would make this explicit).

`poll`/`select`/`epoll` report `POLLIN` while the description has events.
`read` returns whole 24-byte events only; a buffer smaller than one event is
`EINVAL`.  `lseek` is `ESPIPE`.  The probe opens the same node twice and
verifies that both descriptions receive the same post-open key event.

## Test and injection method

```
make test-evdev
```

`tests/linux/evdev_test.py` builds the static glibc probe
`tests/linux/evdev_probe.c`, injects it as `/disk/bin/evdevprobe`, boots
`-M q35 -device virtio-tablet-pci` with a serial socket, an HMP monitor and a
QMP socket, then injects real host input:

* keyboard: QMP `input-send-event` with
  `{"type":"key","data":{"down":...,"key":{"type":"qcode","data":"a"}}}`;
* tablet: QMP `input-send-event` abs x=16000/y=12000 followed by
  `{"type":"btn","data":{"button":"left","down":true/false}}`;
* relative mouse: QMP `input-send-event`
  `{"type":"rel","data":{"axis":"x","value":13}}` and the same for `y`,
  after `mouse_set` selects the PS/2 mouse (first phase) or the USB HID
  mouse (second phase).  HMP `mouse_move` remains a fallback; on QEMU 8.2
  the QMP path works and is reported by the harness.

The harness runs two boots:

1. `-device virtio-tablet-pci`: PS/2 keyboard/mouse + virtio tablet; checks
   `event0`/`event1`/`event2`, EV_KEY, EV_ABS/BTN_LEFT and EV_REL;
2. `-device qemu-xhci -device usb-kbd -device usb-mouse -device usb-tablet`:
   checks that `event3`/`event4`/`event5` appear and that the USB HID
   keyboard, relative pointer and absolute tablet deliver
   EV_KEY/EV_REL/EV_ABS/EV_SYN.  QEMU routes `input-send-event` to the HID
   handler once `mouse_set` selects it; the harness prefers the HID handlers.

Both boots use `-vga std` (HMP/QMP input routing needs an input console even
with `-display none`).

The probe checks the basic devices (read/write/fstat/poll/lseek/errno),
`readdir /dev`, the evdev metadata ioctls, non-blocking `EAGAIN`, poll
readiness, `FIONREAD`, and the injected `EV_KEY`, `EV_ABS`, `EV_REL` and
`EV_SYN` records.  It prints `EVDEV-OK` and exits 0; the harness prints the
exact injection methods it used.

## Explicit non-goals

No udev/netlink hotplug, no libinput/Wayland compositor, no GBM/EGL,
no VT switching, no input grab, no controlling-terminal/job-control model,
no line discipline on `/dev/console`, no MT slots, and no claim that X11,
GTK, Firefox or Zen work.  A separate bounded virtio-gpu KMS M1 path
(`/dev/dri/card0`, raw DRM ioctls, dumb-buffer mmap) is documented in
`docs/DRM_KMS.md`; it does not make evdev a libinput or Wayland stack.
