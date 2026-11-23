# USB 3.x / SuperSpeed on xHCI

Status: **SuperSpeed root ports and SuperSpeed BOT mass storage are implemented
and tested on QEMU 8.2** (`qemu-xhci` + `usb-storage`). The xHCI Supported
Protocol parser, BOS/USB 2.0 Extension/SuperSpeed capability parser, endpoint
companion parser, slot/endpoint context burst fields and PORTSC link-state
tracking are exercised by `make test-usb3`. This is the native xHCI driver, not
a Linux passthrough.

QEMU 8.2 does **not** expose a USB3 hub model: its `usb-hub` is a 12 Mb/s
full-speed device. The SuperSpeed hub class descriptor is therefore parsed and
logged, but downstream enumeration behind an SS hub is deliberately rejected
and remains unverified. No physical USB3 hardware has been tested.

## Scope and observed hardware

Implemented:

- xHCI Supported Protocol capabilities (extended capability ID 2) with the
  major revision (2 or 3) and per-controller USB2/USB3 port ranges.
- Root-port device speed IDs 1 (full), 2 (low), 3 (high), 4 (SuperSpeed
  5 Gb/s) and 5 (SuperSpeed+ 10 Gb/s name only, no 10 Gb/s device tested).
- PORTSC Port Link State tracking (U0/U1/U2/U3/Disabled/RxDetect/Inactive/
  Polling/Recovery/HotReset/Compliance/TestMode/Resume), including link-state
  transition logging and a bounded warm-reset retry on a non-U0 USB3 port.
- USB 3.x device descriptors: `bcdUSB`, the exponent form of
  `bMaxPacketSize0` (9 means 512 bytes on EP0), BOS, USB 2.0 Extension,
  SuperSpeed USB Device Capability and SuperSpeed endpoint companion.
- xHCI slot contexts with Speed ID, route string, root port number, maximum
  exit latency and hub flags; endpoint contexts with max packet, bMaxBurst,
  CErr and average TRB length.
- SuperSpeed bulk BOT storage on a root port, including descriptor read
  retries, BOT reset/recovery and PIT hotplug.
- USB 2.0 hubs and HID on the USB2 port range, unchanged.

Not implemented / not tested:

- SuperSpeed hub **downstream** enumeration. The 12-byte USB 3.0 hub class
  descriptor is read and its port count, characteristics, power-on delay,
  header decode latency, hub delay and DeviceRemovable fields are logged, then
  the device is rejected with an explicit message. QEMU has no SS hub model.
- UAS, multiple LUNs, streams, isochronous endpoints, MSI/MSI-X, U1/U2 link
  power management, USB3 port hotplug behind an SS hub, 10 Gb/s devices or
  physical hardware.
- No bandwidth calculation or xHCI bandwidth negotiation.

## Port and protocol mapping

`bring_up` walks `HCCPARAMS1[31:16]` as a dword offset through the xHCI
extended capability list. Each Supported Protocol entry is decoded as:

```
dword 0: [31:24] major revision   [23:16] minor revision
         [15:8]  next dword off   [7:0]   capability ID = 2
dword 1: four-character protocol name ("USB ")
dword 2: [31:16] protocol defined [15:8]  port count
         [7:0]   first port (1-based)
```

QEMU's `qemu-xhci` sets `XHCI_FLAG_SS_FIRST`; its capability list is:

```
HCCPARAMS1 xECP = 8 dwords (offset 0x20)
  0x20: dword0 = 0x02000402  (cap 2, next 4, revision 2.0)
  0x24: dword1 = "USB "      (0x20425355)
  0x28: dword2 = 0x00000405  (first port 5, count 4)
  0x2c: dword3 = 0

  0x30: dword0 = 0x03000002  (cap 2, next 0, revision 3.0)
  0x34: dword1 = "USB "
  0x38: dword2 = 0x00000401  (first port 1, count 4)
  0x3c: dword3 = 0
```

so the register-to-device map is:

```
xHCI PORTSC index:   1    2    3    4  |  5    6    7    8
capability class:   USB3 USB3 USB3 USB3 | USB2 USB2 USB2 USB2
QEMU usb-bus port:   1    2    3    4  |  1    2    3    4
```

A `usb-storage` device (which has a SuperSpeed descriptor) attached to
`bus=xhci.0,port=1` therefore selects xHCI port 1 at 5 Gb/s, while a
full-speed `usb-hub` attached to the same bus port selects xHCI port 5 at
12 Mb/s. The driver never hard-codes this layout; it uses the capability list.
Tests that need the USB2 side use bus port 2, which appears as guest root port
6.

### Port state diagram

```
                 connect                       link training
  RxDetect -----------------> Polling ----------------------> U0
     ^                          |                            |
     | disconnect               | training failure           | PR (hot reset)
     |                          v                            v
     +---------------------- Inactive <------------------ Recovery
                                  |
                                  | warm reset (PORT_WR) when CAS/non-U0
                                  v
                                 U0

  PORTSC: CCS=1, PED=1, PLS=U0, speed=4 (SuperSpeed) is the usable state.
```

`reset_port` writes `PORT_PR` for a normal reset (or `PORT_WR` when
`PORT_CAS` is set), waits for `PORT_RC`/`PORT_PED`, then requires PLS=U0 on a
USB3 port. If the link is not U0 within 100 ms it retries once with `PORT_WR`
and waits up to 200 ms; failure returns no device instead of creating a slot
against a dead link. QEMU reports U0 immediately, so the retry path is not
exercised by the test and is documented as a hardware-safety path, not as
tested hardware evidence.

## Descriptor walk-through (QEMU `usb-storage`)

Device descriptor (SuperSpeed variant):

```
12 01 00 03 00 00 00 09  f4 46 01 00 00 01 01 02 03 01
             ^bcdUSB=0x0300        ^idVendor=0x46f4 (CRC16 of "QEMU")
                                  ^bMaxPacketSize0=9 -> EP0 512 bytes
```

BOS (22 bytes, 2 capabilities):

```
05 0F 16 00 02                    BOS: 22 bytes, 2 device caps
07 10 02 02 00 00 00              USB 2.0 Extension, LPM supported
0A 10 03 00 0E 00 01 0A 20 00      SuperSpeed cap:
                                    bmAttributes=0
                                    wSpeedsSupported=0x000e (FS|HS|SS)
                                    bFunctionalitySupport=1 (full speed)
                                    bU1DevExitLat=10 us
                                    wU2DevExitLat=32 us
```

The driver stores these fields and sets the xHCI slot context Max Exit Latency
to `max(U1, U2)` = 32 us. A BOS failure is logged and enumeration continues
with latency 0 rather than dropping a working device.

SuperSpeed configuration (abridged):

```
09 02 ... 09 04 00 00 02 08 06 50
07 05 81 02 00 04 00              bulk IN, wMaxPacketSize=1024
06 30 0F 00 00 00                 SS companion: bMaxBurst=15, bytes/interval=0
07 05 02 02 00 04 00              bulk OUT, wMaxPacketSize=1024
06 30 0F 00 00 00                 SS companion: bMaxBurst=15, bytes/interval=0
```

`parse_config` and `parse_bot_config` attach the companion to the immediately
preceding IN/OUT endpoint. For BOT this produces endpoint contexts:

```
slot context dword 0: route | speed=4 | context entries
slot context dword 1: max exit latency 32 | root hub port 1 | ports (hub only)
slot context dword 2: TT fields only for a USB2 parent
EP context dword 0:  interval (0 for bulk)
EP context dword 1:  CErr=3 | type=2/6 | MaxBurstSize=15 | MaxPacketSize=1024
EP context dword 2/3: ring dequeue | DCS=1
EP context dword 4:  average TRB length = max packet * (burst + 1)
```

`wBytesPerInterval` is parsed and displayed for interrupt endpoints; it is not
used for bulk transfers. SuperSpeed HID is not testable in QEMU (see below).

## Descriptor retries

`GET_DESCRIPTOR` for the device, configuration and BOS descriptors is retried
three times on timeout or a USB transaction error (never on STALL or a
malformed descriptor). Before a retry the driver issues
Stop Endpoint/Reset Endpoint/Set TR Dequeue Pointer for EP0 and matches every
control completion against the setup/data/status TRB addresses, so a stale
Transfer Event from the abandoned attempt cannot satisfy the retry. This is the
same completion-matching discipline used by the bulk storage path.

## Test evidence

`tests/usb/usb3_test.py` (`make test-usb3`) runs one BIOS boot under QEMU/TCG:

```
-device qemu-xhci,id=xhci
-device usb-storage,drive=ssstick,bus=xhci.0,port=1,id=ssstick
-drive id=ssstick,file=...,if=none,format=raw
-device usb-hub,bus=xhci.0,port=2,id=hub0
-device usb-kbd,bus=xhci.0,port=2.1,id=kbd1
-drive id=ss2,file=...,if=none,format=raw
-drive id=ss3,file=...,if=none,format=raw
```

The test records `qemu-xhci,help` (`p2/p3`, defaults 4/4), `usb-hub,help`
(no speed/usb_version property), `usb-kbd,help` (`usb_version` default 2) and
proves that `usb-kbd,usb_version=3` is rejected by QEMU with
`Invalid usb version 3`. It then checks:

- host QEMU monitor `info usb` reports `Speed 5000 Mb/s` for the MSD and
  `Speed 12 Mb/s` for the hub;
- guest boot lines:

```
  xhci: supported protocol USB 2.0 at ports 5..=8 (4 ports, defined 0x0000)
  xhci: supported protocol USB 3.0 at ports 1..=4 (4 ports, defined 0x0000)
  usb: port 1 enabled, super-speed (id 4), link U0
  usb: device 46f4:0001 on root port 1 route 0x0, super-speed, link U0, bcdUSB 3.00, slot 1
  usb: BOS 22 bytes, 2 cap(s), USB2-ext attr 0x00000002, SS speeds 0x000e func 1, U1 10 us, U2 32 us, max exit 32 us
  usb: SuperSpeed BOT endpoint companions: IN max burst 15, OUT max burst 15, bytes/interval 0/0
  usb: mass storage ready (port 1, super-speed, slot 1, 46f4:0001, BOT LUN 0, SS bulk burst)
  usb: mass storage SuperSpeed endpoints: IN burst 15 x 1024 B, OUT burst 15 x 1024 B
  usb: hub ready (root port 6, route 0x0, full-speed, 8 ports, power 2 ms, single TT)
  usb: HID keyboard ready (root port 6, route 0x1, full-speed, slot 3, 0627:0001)
```

- `usb` reports the protocol map, `bcdUSB 3.00`, `link U0`, the BOS fields and
  the SS burst; `blk` reports `usb0` with 131072 sectors;
- FAT32 mount/read/write on `usb0`, `usb reset` (BOT reset + xHCI endpoint
  recovery), then a read proving both bulk pipes still work;
- monitor hot-add of a second SS `usb-storage` on bus port 3 (guest root port
  3), `blk` `usb1`, `device_del`, removal, re-add, re-enumeration at
  `super-speed` with the same BOS fields, and final removal;
- host `fsck.vfat -n` and `mtype ::/SS3.TXT` prove the guest write reached the
  image.

Expected final lines:

```
usb3_test: PASS
  PASS xHCI Supported Protocol: USB 3.0 ports 1..4, USB 2.0 ports 5..8
  PASS SuperSpeed root port 1: speed id 4 (5 Gb/s), link U0
  PASS BOS 22 bytes/2 caps: USB2 LPM extension, SS speeds 0x000e, U1 10us U2 32us
  PASS SS bulk endpoint companion: bMaxBurst 15, 1024-byte packets
  PASS SS BOT storage: usb0 FAT32 mount/read/write, usb reset recovery
  PASS host fsck.vfat -n and mtype prove the guest SS write
  PASS monitor hot-add/remove/re-add of a second SS BOT device
  PASS USB2 hub + keyboard at root port 6 unchanged (12 Mb/s hub)
  PASS QEMU 8.2 has no SuperSpeed hub/HID model; SS hub path untested
```

The existing `make test-usb`, `make test-usb-hub` and
`make test-usb-storage` remain the USB2/HID/topology/storage gates. Note that
QEMU's `usb-storage` also has a SuperSpeed descriptor when no `port=` is
given, so `test-usb-storage` can run its storage matrix over the SS path too;
it does not assert the speed.

## Limits / gaps

- **No USB3 hub model in QEMU 8.2.** `usb-hub` is 12 Mb/s full-speed with no
  SuperSpeed descriptor or property. The SS hub class descriptor parser is
  implemented and the rejection message is explicit, but no SS hub has been
  enumerated and no downstream SS device behind a hub has been tested.
- **No SuperSpeed HID model in QEMU 8.2.** `usb-kbd,usb_version=3` is rejected
  by QEMU. The interrupt-endpoint SS companion/burst context path is
  implemented but not exercised by a device.
- UAS is not supported. A UAS interface (protocol 0x62) is not a BOT device and
  is ignored; only BOT (`0x50`) is probed.
- No streams, isochronous transfers, multiple LUNs, 4Kn USB sectors, MSI/MSI-X,
  U1/U2 link PM, bandwidth negotiation, suspend/resume or physical USB3
  hardware.
- Root ports are polled every 10 ms; hubs every 200 ms. USB3 hotplug is
  therefore polled, not interrupt-driven.
- The three-shot descriptor retry and warm-reset recovery paths are bounded and
  coded, but QEMU 8.2 did not produce a timeout/CAS case, so they are not
  exercised by the gate; no fault injection was performed.
- DMA pages of removed devices are not returned to the PMM; at most 8 devices
  and 4 BOT slots.
- QEMU/TCG timing is not a performance measurement. No throughput claim is
  made for burst mode or SuperSpeed.
