# USB mass storage (xHCI BOT)

Status: implemented and tested on QEMU 8.2 (`qemu-xhci`); polled from the PIT
like the existing HID path. This is a native xHCI + USB BOT + SCSI driver, not
a Linux passthrough and not a block-device shim.

## Scope

- xHCI root ports (including SuperSpeed, see `docs/USB3.md`) and USB 2.0
  hubs; one BOT interface per device, one LUN (LUN 0). See
  `docs/USB_HUBS.md` for hub topology/hotplug.
- Interface class `0x08`, subclass `0x06` (SCSI transparent), protocol `0x50`
  (Bulk-Only Transport). One bulk-IN and one bulk-OUT endpoint.
- 512-byte logical sectors. Any other READ CAPACITY block length (including
  4 KiB) is logged and the device is not registered; no silent truncation.
- MBR and GPT partition scan, then normal `mount usb0[:N] /mnt` through the
  VFS (FAT32, FerrumFS, FFS2 are the existing filesystem drivers).
- `READ CAPACITY(10)` plus `READ(16)`/`WRITE(16)` when the device reports more
  than 2 TiB. A saturated READ CAPACITY(10) with a failing CAPACITY(16) is
  reported as the honest 2 TiB limit.
- `SYNCHRONIZE CACHE(10)` is the flush path used by filesystem sync/unmount.
- USB 2.0 hub topology and hotplug are supported (see `docs/USB_HUBS.md`);
  no SuperSpeed hubs, UAS, multiple LUNs, 4Kn, or USB-attached SATA bridges.
  SuperSpeed root-port BOT is supported and tested (see `docs/USB3.md`).

## xHCI endpoint setup

`Controller::configure_storage_endpoints` writes one input context containing
the slot context and both endpoint contexts, with the ICC add flags for the
two DCIs and `Context Entries` set to the highest DCI. Bulk endpoint context:

- endpoint state 0, Max Burst Size from the SuperSpeed endpoint companion
  (QEMU SS storage reports bMaxBurst=15; 0 for USB2),
- endpoint type 2 (bulk OUT) or 6 (bulk IN),
- CErr 3, max packet from the endpoint descriptor (64/512/1024),
- 64-bit dequeue pointer with DCS=1, average TRB length =
  max packet * (max burst + 1).

Each endpoint has a 16-TRB ring with a Link TRB and Toggle Cycle. A Normal TRB
carries the data buffer physical address, the transfer length, IOC and ISP.
Completions are collected by the existing event-ring drainer; storage waits
record the slot, DCI, TRB address, completion code and residual. The PIT poller
and storage commands are serialised with `STORAGE_LOCK` (interrupts disabled),
so a completion cannot be lost between submitting a TRB and reading it.

## BOT state machine

One command at a time, through a 64 KiB DMA bounce buffer:

1. CBW (31 bytes) on bulk OUT: signature `USBC`, monotonic tag, data length,
   direction flag, LUN, CDB length and CDB.
2. Optional data stage on bulk IN/OUT, bounded to 64 KiB. Filesystem requests
   larger than 128 sectors are split into several READ/WRITE commands.
3. CSW (13 bytes) on bulk IN: signature `USBS`, tag match, residue and status.
   A status of 1 triggers REQUEST SENSE; status 2 is a phase error and triggers
   reset recovery.
4. STALL, signature/tag mismatch, bad residue or timeout triggers BOT reset,
   `ClearFeature(ENDPOINT_HALT)` on both pipes, and the xHCI sequence
   Stop Endpoint -> Reset Endpoint -> Set TR Dequeue Pointer -> doorbell.

`usb reset` exposes the same recovery path from the shell, and the storage test
runs a read after it to prove both pipes still work.

## Block layer integration

`block::init` registers every successfully probed slot as `usb0`, `usb1`, ...
(up to four slots) with `DeviceKind::Usb { index }`. Reads and writes go through
`usb::storage_read`/`storage_write`, which validate the capacity on every
request and reject unsupported sector sizes. `Device::read_extent` submits one
bounded SCSI command for USB rather than one command per 512-byte sector. The
device is then handled by the existing MBR/GPT scanner and mount table exactly
like ATA/AHCI/NVMe.

## Test evidence

`tests/usb/usb_storage_test.py` (run with `make test-usb-storage`) covers:

- whole-disk FAT32: enumerate `usb0`, READ CAPACITY (64 MiB), `blk`, mount,
  8.3 and LFN reads, create a file and a directory, `usb reset`, read again,
  then host `fsck.vfat -n`, `mdir` and `mtype`;
- GPT/USB: `usb0:1`, mount/read/write, partition extraction and host fsck;
- raw FerrumFS on `usb0`: mount, `stat /mnt/bin/js`, write a file, then
  `hostfs --get` proves the write in the raw image;
- read-only FFS2 on `usb0`: host `ffs2-mkfs`/`ffs2-write` fixture, kernel
  mount, `cat`, and a host `ffs2-read` cross-check;
- 4Kn: QEMU `usb-bot` + `scsi-hd,logical_block_size=4096` must be rejected
  with `unsupported logical block size 4096` and must not appear in `blk`;
- 2.25 TiB sparse GPT image: the device reports 4,831,838,208 sectors,
  `READ CAPACITY(16)` is used, the log says `64-bit LBA`, and mount/read/write
  use READ(16)/WRITE(16) before a host fsck.

QEMU 8.2's classic `usb-storage` creates its internal `scsi-hd` with a
hard-coded 512-byte block size, so the 4Kn case uses `usb-bot` with an explicit
`scsi-hd` instead. This is an emulator limitation, not a driver shortcut.

## Limits / gaps

- Polled, not interrupt-driven (the existing xHCI HID path is polled too).
- No SuperSpeed hub downstream enumeration, UAS, multiple LUNs or 4Kn. No
  write-protect reporting, discard/UNMAP, FUA or NCQ. Mounted-removal
  behaviour is in `docs/USB_HUBS.md`.
- SuperSpeed bulk endpoints program the descriptor's bMaxBurst (15 for QEMU's
  `usb-storage`) and 1024-byte packets; 64 KiB TDs are still used. `make
  test-usb3` proves the SS path; see `docs/USB3.md` for the exact QEMU
  evidence and gaps.
- No performance claims; the 64 KiB bounce buffer and one-command-at-a-time
  BOT state machine favour correctness and bounded memory.
