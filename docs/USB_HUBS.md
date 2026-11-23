# USB 2.0 hubs, topology and hotplug

Status: USB 2.0 hubs implemented and tested on QEMU 8.2 (`qemu-xhci` +
`usb-hub`); polled from the PIT. This is a native xHCI/USB hub driver, not a
Linux passthrough. USB 3.x **root ports** are covered by `docs/USB3.md`;
SuperSpeed hub downstream enumeration is not supported (QEMU 8.2 has no USB3
hub model, so the class descriptor is parsed and rejected rather than claimed).

## Scope

- Root ports and USB 2.0 hubs (device/interface class `0x09`).
- Up to 15 downstream ports per hub, up to five hub levels (xHCI 20-bit route
  string), one device per downstream port.
- Low/full/high-speed children. Low/full-speed children behind a high-speed
  hub get the parent TT slot/port in the xHCI slot context; a multi-TT hub is
  used in single-TT alternate setting 0 and logged as such.
- HID keyboard/mouse/tablet and BOT storage behind hubs use the existing
  device drivers unchanged.
- SuperSpeed root ports are supported by the same enumeration path
  (`docs/USB3.md`). A USB 3.0 hub class descriptor is read, logged and rejected
  because QEMU 8.2 has no USB3 hub model; no downstream SS hub enumeration is
  claimed. No EHCI/UHCI, no isochronous endpoints, no UAS/multi-LUN, no hub
  interrupt-endpoint status queue (ports are polled with GET_PORT_STATUS), no
  suspend/resume.

## Enumeration

`enumerate_device(parent, parent_port, root_port, route, tier, speed, link)`
is the single entry point for root and downstream devices. It allocates a free
`UsbDev` slot, enables an xHCI slot, and fills the slot context with:

- route string (port nibble per tier, first hub port in bits 3:0),
- speed ID and current PORTSC link state,
- root hub port number and, for SuperSpeed devices, Max Exit Latency,
- TT slot/port for low/full-speed children behind a high-speed hub,
- hub flag, Number of Ports and TT think time after the hub descriptor is read.

For hubs, `configure_hub` sets the single configuration, reads the 9-byte hub
class descriptor (`0x29`) for USB2 hubs, rejects 0 or >15 ports, powers every
downstream port, waits `bPwrOn2PwrGood * 2 ms` (bounded), updates the slot
context with `Configure Endpoint` (slot flag only), and enumerates connected
ports. A SuperSpeed hub instead uses the 12-byte USB 3.0 descriptor; its fields
are logged and the device is rejected (no QEMU USB3 hub model). Port reset uses
`SetPortFeature(PORT_RESET)`, waits for `C_PORT_RESET`/`PORT_ENABLE`, clears
the change features and decodes low-/high-speed bits. Full-speed is the default
when neither bit is set.

## Routing / teardown

Every `UsbDev` stores `parent`, `parent_port`, `root_port`, `route` and
`tier`. A downstream route is
`parent.route | (port << (4 * (parent.tier - 1)))`; tier 6/7 is rejected
because it does not fit xHCI's 20-bit route string. Children are removed
depth-first. `TRB_DISABLE_SLOT` frees the xHCI slot and DCBAA entry; the
transfer events that QEMU may still deliver for the old slot are drained
after the disable.

## Hotplug

The PIT calls `usb::poll` at 1 kHz. Root ports are scanned every 10 ms for
`PORT_CSC`/current CCS; hubs every 200 ms with a four-byte
`GET_PORT_STATUS` per port. A connect resets the port and enumerates; a
disconnect removes the subtree. Port reset/enable/over-current change bits are
cleared with `ClearPortFeature`.

Block integration:

- A hot-added BOT device is probed normally, then
  `block::add_usb_storage` adds the `usbN` device, scans MBR/GPT and publishes
  volumes; `storage.block_dev` records the block index.
- `usb remove <device-index>` checks the whole subtree for a mounted
  filesystem and returns `EBUSY` without tearing anything down.
- A physical unplug cannot return an error to userspace. If storage is
  mounted, `remove_device` logs `remove refused: filesystem mounted (EBUSY)`,
  keeps the block device/volume registered but marks the storage slot
  `OFFLINE`; subsequent block I/O returns `NoDevice`/I/O error. If it is not
  mounted, the block device and its volumes are removed.
- Hubs and HID devices have no block registration; their slots, endpoint
  rings and report buffers are torn down immediately.

## Test evidence

`tests/usb/usb_hub_test.py` (run with `make test-usb-hub`):

- pre-attached tree: hub at root port 5, HID keyboard on downstream port 1,
  BOT storage on port 2, nested hub on port 5 and mouse on its port 1. The
  guest reports routes `0x0`, `0x1`, `0x2`, `0x5` and `0x15`, with parent
  links `0:1`, `0:2`, `0:5` and `3:1`; the keyboard drives `/bin/inputtest`
  (`INPUTTEST OK`, USB key releases), storage mounts as `usb0` and host
  `fsck.vfat -n`/`mtype` prove the writes;
- hotplug: QEMU monitor `device_add`/`device_del` of a hub keyboard (route
  `0x3`), a root-port keyboard (root port 6), and a hub `usb-storage`; the
  storage mounts, writes, `usb remove` returns EBUSY, physical removal logs
  EBUSY and leaves `usb0` OFFLINE, and the host image passes `fsck.vfat -n`
  and `mtype`.

QEMU's `usb-hub` is USB 1.1 full-speed (12 Mb/s), so high-speed hub TT paths
are implemented and emitted in the slot context but are not exercised by the
QEMU test. QEMU root-port numbering differs from xHCI hardware numbering: the
QEMU `usb-kbd,bus=xhci.0,port=2` test attaches at guest root port 6.

## Limits / gaps

- Polled GET_PORT_STATUS, not the hub interrupt-IN status endpoint; 200 ms
  hub hotplug latency and continuous control traffic.
- No SuperSpeed hub downstream enumeration (USB3 hub descriptors are parsed
  and rejected because QEMU 8.2 has no USB3 hub model), multi-TT operation, hub
  suspend/resume, port indicators, over-current recovery beyond
  clearing/logging, or hubs on hubs beyond the route-string depth.
- Removed devices' DMA pages are not returned to the PMM; the number of
  live USB devices is capped at 8 and storage slots at 4.
- QEMU/TCG only; no real USB hardware, high-speed TT hub or 4Kn hub child
  hardware has been tested.
