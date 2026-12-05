# Drivers: block, USB, audio and input

FerrumOS drivers are in-tree, freestanding kernel code. There is no Linux
driver model, no loadable modules, no libc and no third-party kernel crate.
Every device is probed once from `kernel_main`; storage and input are polled
except where noted. The test machine is QEMU 8.2 with TCG and no `/dev/kvm`;
no physical-hardware validation is claimed.

Status vocabulary: **Implemented** (code plus a test gate), **Bounded** (works
within stated limits), **Partial** (some paths work), **Not implemented**.

The interrupt machinery behind NVMe and the ISA routes is in
[IRQ](IRQ.md); filesystem mounting and on-disk formats are in
[FILESYSTEM](FILESYSTEM.md); the NIC is in [NETWORKING](NETWORKING.md).

## Driver map

| Subsystem | Device | Completion | User-visible |
|---|---|---|---|
| Block | ATA PIO + bus-master DMA (legacy IDE) | polled | `ata0m`…`ata1s` block names, VFS mount |
| Block | AHCI/SATA | polled | `ahciN`, VFS mount, `ahci` shell |
| Block | NVMe | MSI-X/MSI or polled | `nvme0`, VFS mount, `nvme` shell |
| Block | virtio-blk 1.0 | polled | `vdN`, VFS mount |
| Block | USB BOT/SCSI | polled from PIT | `usbN`, VFS mount, `usb` shell |
| USB | xHCI host controller | polled from PIT | HID and storage children |
| USB | HID keyboard/mouse/tablet | polled | `crate::input`, `/dev/input/eventN` |
| Audio | Intel HDA playback + monitor capture | polled by mixer task; capture paced by LPIB | `/dev/audio`, `/dev/audioctl`, `/dev/snd/*` |
| Input | PS/2 keyboard/mouse | IRQ1/IRQ12 | `crate::input`, evdev |
| Input | virtio-tablet | polled from PIT | `crate::input`, evdev |
| GPU | virtio-gpu 1.0 (2D KMS + virgl 3D) | polled control queue | `/dev/dri/card0`, `/dev/dri/renderD128`, EGL/GLES2 |
| Input | USB HID | polled from PIT | `crate::input`, evdev |
| Net | e1000/e1000e (8254x, 82574L, I21x) | polled `netd` + optional one-vector MSI-X (e1000e) | `net`, `pci`, RX/TX/link/checksum counters |
| Net | virtio-net 1.0 modern PCI | polled `netd` | `net`, `pci`, RX/TX/link counters |
| Net | Realtek RTL8139 (legacy PCI I/O BAR) | polled `netd` | `net`, `pci`, RX/TX/link counters |
| Net | USB Atheros AR9271 (`ath9k_htc`) | M0: claim + firmware/HTC/WMI only | `wifi` state; no netdev |

The network driver model, `netd`, link debounce, DHCP-on-link-up, e1000e
one-vector MSI-X, checksum offload, the two-NIC interface table and software
802.1Q are in [NETWORKING](NETWORKING.md).  `netd` is a BSP-pinned kernel task
(priority 18) that drains RX, reclaims TX and samples link state every 250 ms.
Packet work is always polled; an e1000e may additionally request one MSI-X
vector, whose ISR only acknowledges/counts causes.  Up to two NICs can be owned
at once; each driver exposes `init_dev(PciDevice)` so two identical functions
are bound independently.  Hardware VLAN filtering/offload is not programmed;
tags are inserted and stripped by `net.rs`.

Evidence: `kernel/src/{ata,ahci,nvme,virtio_blk,usb,hda,audio,input,evdev}.rs`,
`kernel/src/main.rs`, `kernel/src/block.rs`.

## Block layer

`kernel/src/block.rs` is the only path from filesystems to storage. It exposes
512-byte or 4096-byte logical-sector reads, writes and flushes, an MBR/GPT
scanner, and a `VolumeDevice` that pins one partition or a whole disk plus the
read-only flag chosen at mount time.

* **Device table:** 8 devices (`MAX_DEVICES = 8`); **volume table:** 32
  (`MAX_VOLUMES = 32`). A full table drops the new device/volume instead of
  panicking.
* **Registration order:** virtio-blk is probed first, then ATA positions,
  AHCI ports, NVMe namespace 1, virtio-blk registration, and USB BOT slots.
  `block::init()` scans each device for MBR/GPT and publishes volumes.
* **Names:** `ata0m`, `ata0s`, `ata1m`, `ata1s`; `ahci0`, `ahci1`, …;
  `nvme0` (namespace 1 only); `vd0`, `vd1`, … (virtio-blk PCI slot);
  `usb0`…`usb3` (USB storage slot).
* **Sector size:** only 512 and 4096 bytes are accepted
  (`valid_sector_size`). A device that reports anything else is not exposed.
  Partition LBAs, GPT headers/tables, FAT BPB sectors and FFS2 blocks are all
  interpreted in the device's logical sectors. FFS2 therefore maps one 4 KiB
  block per 4Kn LBA; FAT32 requires a matching 4K BPB.
* **Partitioning:** protective MBR plus valid GPT exposes GPT entries; a plain
  MBR exposes up to four primaries; otherwise the whole disk is partition 0.
  GPT validates header and entry CRCs and falls back to the backup header on
  the last LBA. A disk that claims GPT but has no valid table exposes no
  whole-disk fallback.
* **Mounting:** `mount <source> <target>` accepts these names with an optional
  `:N` partition suffix (`:0` is the whole disk). Without a suffix, the first
  recognised filesystem partition is chosen, then the first partition, then
  the whole disk. The mount table has 8 entries; `/` is memfs, `/dev` is
  devtmpfs, and the boot scan auto-mounts an FFS2 type-`0x99` volume at
  `/disk` and a FAT32 type-`0xEF` volume read-only at `/esp`.
* **Flush:** `flush()` is the block layer's only barrier primitive and reaches
  a real device command: ATA `FLUSH CACHE`, AHCI `FLUSH CACHE EXT`, NVMe
  `FLUSH`, virtio-blk `VIRTIO_BLK_T_FLUSH`, USB `SYNCHRONIZE CACHE(10)`.
  FFS2 issues flushes between its data, metadata and superblock phases. A
  filesystem write is not silently followed by a per-transfer flush.
* **Errors:** `Io`, `OutOfRange`, `ReadOnly`, `Unsupported`, `NoDevice`.
* **Limits:** no hotplug for ATA/AHCI/NVMe/virtio-blk; only USB storage can
  appear or disappear at runtime. The boot image's data partition is reached
  through whichever controller firmware exposes it: the q35 test path mounts
  it as `ahci0:2`, while `-M pc` filesystem suites exercise the ATA bus-master/PIO path.

Evidence: `kernel/src/block.rs` (`MAX_DEVICES`, `MAX_VOLUMES`,
`valid_sector_size`, `scan_device`, `add_device`, `flush`), `kernel/src/vfs.rs`
(`mount_boot`), `docs/FILESYSTEM.md`.

## ATA PIO and bus-master DMA

**Implemented, Bounded.** `kernel/src/ata.rs` drives the four legacy IDE
positions (primary/secondary × master/slave) through `0x1F0`/`0x170` and the
control ports.

* The preferred path is PCI bus-master DMA: the driver finds the IDE
  controller's bus-master function, enables `COMMAND_BUS_MASTER`, allocates a
  PRDT page plus 16 data pages below 4 GiB, and issues `READ DMA`/`WRITE DMA`
  with polled `BMIDEA`/`BMIDEE` and device status. There is no ATA IRQ
  handler; IRQ14/15 are never enabled.
* Transfers are bounded at 128 sectors / 64 KiB per command and 16 PRDT
  entries. Any DMA error/timeout stops the engine, resets the channel and
  retries the whole request through the byte-identical PIO path; three
  failures disable DMA for that drive.
* `IDENTIFY` must report LBA support and DMA capability. LBA28 covers the
  low 128 GiB; LBA48 is used for a drive that advertises it and needs the high
  range. The block layer still refuses non-512-byte ATA media.
* Timeouts are 10 s per command with bounded retries. `flush()` issues
  `FLUSH CACHE` (`0xE7`, or `0xEA` on an LBA48 drive); writes do not flush per
  transfer because FFS2 orders its own data/metadata/superblock barriers.
* The block layer probes all four positions; an empty slave is normal.
* The DMA path is verified on QEMU i440fx PIIX3 by
  `tests/fs/ata_dma_test.py` (not a `make` target). It compares DMA and
  `FERRUM_ATA_FORCE_PIO=1` kernels on the same FFS2 image and requires
  byte-identical data and fsck-clean media; it does not claim a speedup.
  The opt-in LBA48 high-offset and injected-failure phases both passed on the
  merged tree: high-LBA reads/writes used `READ/WRITE DMA EXT`, and an injected
  post-DRQ timeout recovered through PIO and resumed DMA. The final merged-tree
  2-round 8 MiB A/B measured medians of **read 1.07x / write 1.09x**
  DMA-vs-PIO; all four rounds produced identical read/write FNV and post-write
  SHA-256 (`72c14d9b...`) and host fsck was clean. Both ratios are below the
  harness's 1.10x informational note, so this is a correctness and fallback
  result, not a speedup claim. No physical-hardware or UDMA-mode negotiation
  claim is made.

Evidence: `kernel/src/ata.rs` (`setup_dma`, `dma_ok`, bus-master probe, PRDT setup,
`read_sectors_locked`, `write_sectors_locked`, `flush`),
`kernel/src/block.rs`, `tests/fs/ata_dma_test.py`, `tests/fs/ata_dma.c`.

## AHCI/SATA

**Implemented, Bounded.** `kernel/src/ahci.rs` uses the ABAR in BAR5, the port
command list and a single command slot per port.

* Up to 32 ports are considered (`MAX_PORTS = 32`) and a port is programmed
  only when `PxSSTS.DET` reports a device. BAR size is checked before any port
  register is touched.
* One command slot per port, one transfer at a time, protected by a
  non-IRQ-disabling `SpinLock`; the PIT and scheduler keep running during a
  device timeout. No interrupts, no MSI, no port multiplier, no hotplug.
* A single command moves at most 64 KiB (`AHCI_MAX_TRANSFER`), staged through
  a per-port bounce window. `READ/WRITE DMA` is used, switching to the EXT
  (LBA48) form for high LBAs or an LBA48-capable disk, with `FLUSH CACHE EXT`
  for `flush()`.
* Logical sector size comes from `IDENTIFY` words 117/118 when advertised;
  512 and 4096 are accepted, any other geometry is refused. On the q35 test
  machine the boot image appears on AHCI and `/disk` is `ahci0:2`.
* Command timeout is 10 s; a timeout or task-file error triggers a bounded
  port stop/restart. Eight error reports are logged before suppression.
* QEMU 8.2 cannot instantiate a 4096-byte-LBA `ide-hd` drive, so the 4Kn AHCI
  data path is code-complete but not machine-tested on this host. NVMe 4Kn
  covers the block/filesystem 4Kn paths end to end.

Evidence: `kernel/src/ahci.rs` (`MAX_PORTS`, `AHCI_MAX_TRANSFER`,
`flush_cache`, `Waiter::new(10_000)`), `tests/fs/ahci_nvme_mount_test.py`,
`tests/fs/4kn_test.py` (AHCI probe and recorded QEMU limitation).

## NVMe

**Implemented, Bounded.** `kernel/src/nvme.rs` drives one controller, one
admin queue pair and one I/O queue pair for namespace 1.

* One admin and one I/O queue, depth `min(CAP.MQES + 1, 16)`
  (`DEFAULT_QUEUE_DEPTH = 16`). No per-CPU queues, no multiple namespaces, no
  SR-IOV, no hotplug.
* Identify Controller/Namespace; the active LBA format supplies 512- or
  4096-byte logical sectors. The namespace must be present and formatted.
* Requests are limited to 1 MiB (`MAX_IO_BYTES`) and to `min(MDTS, 1 MiB)`;
  LBA and count are checked against `nsze`. PRP1/PRP2 plus a one-page PRP list
  cover up to 512 pages; transfers are staged through a 64 KiB contiguous
  bounce window (one page if the PMM cannot provide it) because kernel stacks
  are high-half mapped and cannot be handed to the controller as PRP pages.
* `FLUSH` is the barrier. A lost completion marks the I/O queue unusable
  (`io_ready = false`) rather than issuing another command into an unknown
  queue state.
* Completion is interrupt-driven when MSI-X (preferred) or MSI is available,
  with a polled fallback; see [IRQ](IRQ.md). `nvme irq off|on|status` masks and
  reprograms the function. If the capability is absent or rejected the driver
  stays polled and says so.
* Shell access is direct: `nvme info`, `nvme read <lba> [count]`,
  `nvme write <lba> <byte>`, `nvme selftest`, `nvme irq ...`. The same
  namespace also registers as `nvme0` for the VFS mount path.
* Timeouts are 10 s for I/O and `CAP.TO` (bounded) for controller bring-up.
  A fatal `CSTS.CFS` is reported, not retried forever.

Evidence: `kernel/src/nvme.rs` (`DEFAULT_QUEUE_DEPTH`, `MAX_IO_BYTES`,
`build_prps`, `transfer_bytes`, `cmd_*`), `tests/irq/irq_test.py`,
`tests/fs/ahci_nvme_mount_test.py`, `tests/fs/4kn_test.py`,
`tests/nvme/nvme_test.py` (host-side script; not a Makefile gate).

## virtio-blk 1.0

**Implemented, Bounded.** `kernel/src/virtio.rs` implements the modern virtio
PCI transport and `kernel/src/virtio_blk.rs` the block function. virtio-net
shares the transport and is documented in [NETWORKING](NETWORKING.md).

* Modern IDs only: `0x1042` for block, `0x1041` for net; transitional IDs are
  accepted only when the modern capability set is present. A
  `disable-modern=on` device is rejected, not driven through an I/O BAR.
* One split virtqueue for block, **8 descriptors**; DMA rings are separate
  page-aligned PMM pages. Descriptor/avail/used addresses are written before
  `queue_enable`. Completion is used-ring polling; queue MSI-X vector is
  written `0xffff`, so no virtio function requests MSI/MSI-X.
* One synchronous request at a time: 16-byte header, 0–64 KiB data bounce
  buffer, 1-byte status. `VIRTIO_BLK_F_FLUSH` is negotiated, and
  `VIRTIO_BLK_F_BLK_SIZE` supplies 512 or 4096. A capacity not divisible by 8
  on a 4Kn device is rejected. Request sector fields stay in 512-byte units.
* `VIRTIO_BLK_F_RO` is honoured. Timeout is 10 s (`REQUEST_MS`), followed by a
  full reset/feature/queue handshake and one re-issue; two consecutive
  recoveries are allowed, after which the device goes offline. The queue is
  released on recovery.
* Registers as `vd0`…`vd3` (`MAX_DEVICES = 4`) with the normal block-layer
  geometry and partition scan. No separate `virtio` shell command.
* No hotplug, no multi-queue, no packed rings, no indirect descriptors, no
  event index, no MRG_RXBUF/offloads for net, no IOMMU/`ACCESS_PLATFORM`.

Evidence: `kernel/src/virtio.rs`, `kernel/src/virtio_blk.rs`
(`QUEUE_SIZE = 8`, `BOUNCE_BYTES`, `MAX_RECOVERIES = 2`),
`tests/virtio/virtio_blk_test.py` (`make test-virtio-blk`).

## virtio-gpu / virgl

`kernel/src/drm.rs` owns a modern virtio-gpu 1.0 PCI function.  The 2D path
creates resources, attaches one contiguous backing run, transfers and scans
out through KMS.  When `VIRTIO_GPU_F_VIRGL` is offered the same driver
negotiates it, downloads the virgl/virgl2 capsets, creates context 1 with the
selected capset, and exposes the Linux virtgpu render-node UAPI
(`GETPARAM`, `CONTEXT_INIT`, `RESOURCE_CREATE`, `TRANSFER_*_3D`,
`EXECBUFFER`, `WAIT`, `GET_CAPS`, GEM/PRIME).  `SUBMIT_3D` carries a host
fence and the driver waits for the used-ring response before returning.

The control queue is polled; there is no MSI/MSI-X, GPU scheduler, fence fd,
syncobj execbuffer, blob resource, multiple context, context-preemption or
direct 3D scanout.  Mesa renders into a pbuffer or GBM window and reads pixels
back through `TRANSFER_FROM_HOST_3D`.  `make test-virgl` runs the real
`virtio_gpu_dri.so` EGL/GLES2 path on `-display egl-headless` and skips with an
explicit reason when the host has no openable DRM render node or virglrenderer
cannot initialize.  The host renderer on this test machine is QEMU's software
virglrenderer + Mesa llvmpipe; the guest string starts with `virgl`, which is
the path assertion (a guest softpipe fallback is rejected).  No physical GPU
is claimed.

Evidence: `kernel/src/drm.rs`, `kernel/src/sysfs.rs` (libdrm device topology),
`tests/gpu/virgl_probe.c`, `tests/gpu/virgl_test.py`,
`tests/gpu/stage_mesa.py`, `docs/GRAPHICS.md`.

## USB: xHCI, hubs, HID and BOT storage

**Implemented, Bounded.** `kernel/src/usb.rs` is a native xHCI driver; it is
not a Linux passthrough. The controller is found by PCI class `0x0c/0x03`,
prog-if `0x30`, reset and run with the normal command/event-ring protocol.
Interrupts, MSI/MSI-X and the IOAPIC are not used: the 1 kHz PIT handler calls
`usb::poll()`, which drains the event ring.

* **Fixed resources:** 8 device slots (`MAX_DEVS = 8`), a 64-entry command
  ring, a 256-entry event ring, 8 TRBs per HID endpoint, 64-byte HID report
  buffers, and a 1024-byte control buffer. Four BOT storage slots. The slot
  tables are static; device rings are PMM pages allocated during enumeration.
  There is no EHCI/UHCI companion controller.
* **Hotplug polling:** root ports are scanned every 10 PIT ticks (10 ms) and
  hubs every 200 ticks (200 ms) with a four-byte `GET_PORT_STATUS` per port.
  This is polling, not the hub interrupt-IN status endpoint; hub hotplug
  latency is up to about 200 ms and hub control traffic is continuous.
* **Enumeration:** one entry point handles root and downstream devices. Slot
  contexts carry route string, speed ID, root port, Max Exit Latency for
  SuperSpeed, and TT slot/port for low/full-speed children behind a
  high-speed hub. Descriptors are retried three times on timeout/transaction
  error, never on STALL or a malformed descriptor; stale events from the
  abandoned attempt are drained and matched by TRB address.
* **Hubs:** USB 2.0 hub class `0x09`, 1–15 downstream ports, up to five hub
  levels (20-bit xHCI route string; a sixth hub level is rejected), one device
  per port.
  Ports are powered, reset with `SetPortFeature(PORT_RESET)`, and change bits
  cleared. Multi-TT hubs run in single-TT alternate setting 0. QEMU's
  `usb-hub` is a 12 Mb/s full-speed device, so high-speed TT contexts are
  emitted but not exercised. A USB 3.0 hub descriptor is parsed and logged,
  then the device is rejected: QEMU 8.2 has no SuperSpeed hub model and
  downstream SS enumeration is not implemented.
* **USB 3.x:** xHCI Supported Protocol capabilities define the USB2/USB3 port
  ranges; root ports at speed IDs 4 (SuperSpeed 5 Gb/s) and 5 (SuperSpeed+
  name only) are enumerated, `PORTSC` link state is tracked with a bounded
  warm-reset retry, and BOS, USB 2.0 Extension, SuperSpeed capability and
  endpoint companion descriptors are parsed. Slot/endpoint contexts carry
  `bMaxBurst`, `CErr`, max packet and average TRB length. QEMU's `usb-storage`
  on a USB3 root port is tested at burst 15 × 1024 bytes; USB3 HID and USB3
  hubs are not testable in QEMU 8.2.
* **HID:** boot keyboards, boot mice and absolute HID pointer/tablet reports.
  One interrupt-IN endpoint per device, kept queued with normal TRBs and
  re-armed after each report. Boot keyboard reports emit press/release events
  and feed the shell byte queue; boot mice emit relative motion with the HID
  Y axis inverted for `EV_MOUSE`; absolute reports are scaled to framebuffer
  pixels for `EV_MOUSE_ABS` and normalised to 0..32767 for evdev. Composite
  HID+BOT interfaces are treated as HID only.
* **BOT storage:** interface class `0x08`, subclass `0x06`, protocol `0x50`
  only (UAS is ignored). One LUN (LUN 0), one bulk-IN and one bulk-OUT
  endpoint, 16 TRBs per ring, one command at a time through a 64 KiB DMA
  bounce buffer, at most 128 sectors per SCSI READ/WRITE command, 5 s command
  timeout. CBW/CSW signatures and tags are checked; STALL, tag/signature
  mismatch, bad residue or timeout triggers BOT reset, `ClearFeature(HALT)` on
  both pipes and xHCI stop/reset/set-dequeue recovery. `usb reset` exposes the
  same recovery from the shell.
* **BOT geometry:** 512-byte logical sectors only. Any other READ CAPACITY
  block length (including 4096) is logged and the device is not registered.
  `READ CAPACITY(10)`, `READ(16)`/`WRITE(16)` above 2 TiB, and
  `SYNCHRONIZE CACHE(10)` are implemented. A 2.25 TiB sparse GPT image is
  tested.
* **Hotplug/removal:** a hot-added BOT device is probed, added to the block
  layer and MBR/GPT-scanned. `usb remove <index>` returns `EBUSY` without
  tearing anything down if the subtree has a mounted filesystem. A physical
  unplug while mounted keeps the block device and volume registered but marks
  the storage slot `OFFLINE`; later I/O returns `NoDevice`/I/O error. An
  unmounted device and its volumes are removed normally. HID/hub slots, rings
  and report buffers are torn down immediately. DMA pages of removed devices
  are not returned to the PMM.
* **Shell:** `usb` prints the controller/protocol map and every device with
  address, root port, route, parent, VID:PID, speed, class, HID type and event
  counters. `usb reset`, `usb remove <index>` are diagnostics; storage itself
  is used through `usbN` and the VFS.

Evidence: `kernel/src/usb.rs` (`MAX_DEVS`, `ROOT_POLL_TICKS`,
`HUB_POLL_TICKS`, `HUB_MAX_PORTS`, `STORAGE_SLOTS`,
`STORAGE_MAX_SECTORS`), `kernel/src/usb_hid.rs`, `tests/usb/usb_test.py`,
`tests/usb/usb_hub_test.py`, `tests/usb/usb_storage_test.py`,
`tests/usb/usb3_test.py`.

## USB WiFi: AR9271 / ath9k_htc M0

**M0 scaffold, hardware-blocked.** `kernel/src/wifi.rs` holds the pure USB
configuration/HTC/WMI/802.11 parsers and the host-testable self-test;
`kernel/src/usb_wifi.rs` holds the VFS firmware policy, the bounded HTC/WMI
bring-up state machine and diagnostics; `kernel/src/usb.rs` claims the
vendor interface after xHCI enumeration and owns the four endpoint rings.
The device is USB 2.0 high-speed (`0cf3:9271` family), with EP1 bulk OUT,
EP2 bulk IN, EP3 interrupt IN and EP4 interrupt OUT; EP5/EP6 are unused.

Firmware is read only from the VFS on `wifi load [path]` (never
`include_bytes!` and never during boot, because `/disk` is mounted after
`usb::init`), downloaded through vendor requests `0x30`/`0x31`, then the HTC
target-ready/connect-service/config-pipe/setup-complete and
`WMI_GET_FW_VERSION` exchanges run with checked lengths and 1–2 s timeouts.
The vendored image and ClearBSD license live under
`system/firmware/ath9k_htc/` but are not staged into the default image.  No
scan, association, key install, RF transmit or netdev registration is
implemented, and QEMU has no AR9271 model.  See
[NETWORKING](NETWORKING.md) for the protocol, source citations and the
HTC/WMI scan/802.11/WPA2/IOMMU next steps.

Evidence: `kernel/src/wifi.rs`, `kernel/src/usb_wifi.rs`,
`kernel/src/usb.rs`, `tests/wifi/`, `system/firmware/ath9k_htc/`.

## Intel HDA audio

**Implemented, Bounded (playback + sink-monitor capture).** `kernel/src/hda.rs`
brings up the controller and one output stream; `kernel/src/audio.rs` is the
bounded software mixer.  There is no codec ADC/microphone path; capture is the
explicit sink-monitor loopback described under the ALSA UAPI below.

* Discovery: Intel vendor `0x8086`, PCI class `04:03`, with a device-ID
  allow-list (`0x2668`, `0x293E`, `0x15C8`, `0x1C98`, `0x0F04`, `0x811C`,
  `0x9C20`, `0xA170`, `0x43C8`, `0x51C8`). BAR0 up to 64 KiB. A low BAR uses
  the identity map; a high BAR is mapped page-by-page `PCD|NX` into a private
  kernel window. Memory decode and bus mastering are enabled first.
* Controller reset, bounded `STATESTS` codec poll (500 ms), CORB/RIRB verbs
  (256 entries, 100 ms per verb), and root/function-group/widget enumeration.
  The driver logs `GCAP`/`OSS`, picks the first audio-out converter and an
  output-capable pin, and opens the output amp at maximum gain best-effort.
  One converter/pin pair is used.
* One output stream (`SDO0`, index 4, tag 1), fixed 48 kHz S16LE stereo
  (`STREAM_FORMAT_48K_S16_2CH`), one 128 KiB physically contiguous PCM ring
  and sixteen 8 KiB BDL entries with IOC on the last. `CBL = 131072`,
  `LVI = 15`. Playback starts on the first mixer push; `LPIB` is polled for a
  monotonic consumed-byte count, with producer resynchronisation after an
  idle underrun.
* Mixer: up to **32** per-task clients × **64 KiB** canonical 48 kHz S16LE stereo
  ring (16,384 frames), 512-frame chunks, 44.1 kHz linear resampling,
  mono→stereo upmix, per-client and master gain/mute. A low-priority kernel
  task (`audiomix`, priority 12) pumps every 5 ticks; the write path also
  pumps. The hardware ring is filled to its 128 KiB capacity and a 4 KiB
  silence cushion is maintained when clients are dry.
* Bounds: a write is at most 1 MiB and frame-aligned; a blocked writer waits
  250 ms and then returns a short count or `EAGAIN`; `AUDIO_IOC_CLOSE` drains
  for at most 5 s; `FLUSH_SILENCE` waits at most 3 s. Client slots are
  allocated at boot; opening `/dev/audio` twice in one task shares that task's
  client. A zombie task's client is drained and reclaimed by the pump.
* Nodes: `/dev/audio` (char 14:4) and `/dev/audioctl` (char 10:200), created
  only when the controller is usable. `/dev/audioctl` is a FerrumOS-private
  control node, not OSS `/dev/mixer` or `/dev/dsp`.
* ABI: `AUDIO_IOC_GET_FORMAT 0x4101`, `SET_FORMAT 0x4102`, `GET_GAIN 0x4103`,
  `SET_GAIN 0x4104`, `GET_CLIENT 0x4105`, `GET_STATS 0x4106`, `CLOSE 0x4107`;
  `AUDIOCTL_IOC_GET_INFO 0x4110`, `SET_MASTER 0x4111`, `SET_CLIENT 0x4112`,
  `QUERY_CLIENT 0x4113`, `FLUSH_SILENCE 0x4114`, `SET_CLIENT_FORMAT 0x4115`.
  Unknown ioctls return `ENOTTY`; malformed pointers return `EFAULT`.
* Not implemented: codec ADC/microphone/line-in, HDMI/DP/S/PDIF/USB/Bluetooth
  audio, jack or codec hotplug, runtime power management, more than stereo,
  a hardware mixer matrix, DSP effects, non-S16LE formats, seek/timestamps
  and interrupt-driven HDA completion.  The capture node does not claim a
  microphone: it captures the post-gain frames handed to the output DMA
  engine (see the ALSA section).

### ALSA UAPI and libasound

**Implemented, Bounded (playback + monitor capture).** `kernel/src/alsa.rs`
exposes the Linux ALSA character-device surface that a real `libasound.so.2`
client uses in RW-interleaved mode.  The playback write path copies user
frames into the same HDA DMA ring the software mixer uses; the mixer is
quiesced while an ALSA playback substream owns the stream.  The capture path
is independent and may be open at the same time.

* Nodes: `/dev/snd/controlC0` (char 116:0), `/dev/snd/pcmC0D0p` (116:16),
  `/dev/snd/pcmC0D0c` (116:32) and `/dev/snd/timer` (116:33).
  `controlC0`/`pcmC0D0p`/`pcmC0D0c` exist only when the HDA controller is
  usable; `timer` is independent.
* PCM: one playback substream, 48 kHz S16LE stereo,
  `SNDRV_PCM_ACCESS_RW_INTERLEAVED` and
  `SNDRV_PCM_ACCESS_MMAP_INTERLEAVED`, 2048-frame periods, an 8192..32768-frame
  ring (4..16 BDL periods).  `INFO`, `PVERSION`, `HW_REFINE`, `HW_PARAMS`,
  `HW_FREE`, `SW_PARAMS`, `PREPARE`, `START`, `DROP`, `DRAIN`, `RESET`,
  `PAUSE`/`RESUME`, `WRITEI_FRAMES`, `SYNC_PTR`, `STATUS`, `STATUS_EXT`,
  `DELAY`, `HWSYNC`, `TSTAMP`/`TTSTAMP`, `CHANNEL_INFO`, `REWIND` and
  `FORWARD` are implemented.  `SYNC_PTR` is the status/control path
  libasound's hw plugin uses even without mmap.
* Capture: `pcmC0D0c` is one monitor substream with the same 48 kHz S16LE
  stereo format, 2048-frame periods and an 8192..131072-frame UAPI buffer
  (2.7 s) over a 1 MiB kernel monitor FIFO.
  `INFO` reports `stream=CAPTURE`; `HW_REFINE`/`HW_PARAMS`/`HW_FREE`,
  `SW_PARAMS`, `PREPARE`/`START`/`DROP`/`RESET`, `PAUSE`/`RESUME`, `STATUS`,
  `STATUS_EXT`, `SYNC_PTR`, `DELAY` (0), `HWSYNC`, `READI_FRAMES` and
  `read(2)` are implemented.  `WRITEI_FRAMES`/`write(2)` on the capture node
  return `EBADFD`.  Every frame pushed to the HDA DMA ring by the software
  mixer, the ALSA playback path or the PulseAudio server is also appended to
  a 1 MiB kernel monitor FIFO; frames become readable only after `LPIB`
  shows the matching playback bytes were consumed, so reads and poll wakeups
  are paced by real playback instead of a producer burst.  Idle sinks produce
  no frames (a capture read blocks / poll stays clear); the path never
  substitutes synthetic zero buffers.  An overrun or FIFO flood reports
  `EPIPE`/XRUN and requires PREPARE, like a real capture overrun.
* Limits: this is a sink monitor, not an ADC — there is no microphone,
  line-in, codec input widget, capture mixer or hardware capture.  The UAPI
  is 48 kHz S16LE stereo only (no 44.1/24/32-bit, rate conversion or channel
  remix), one capture substream and one playback substream.  A second capture
  or playback open returns `EBUSY`; playback and capture may be open
  together.  An ALSA playback open while `/dev/audio` mixer clients are
  active also returns `EBUSY` (the software mixer is the multi-client path).
* mmap PCM (playback) is implemented: `SNDRV_PCM_INFO_MMAP` and
  `MMAP_VALID` are set on the playback substream, `hw_params` negotiates
  `SNDRV_PCM_ACCESS_MMAP_INTERLEAVED`, and a plain `mmap(2)` of
  `/dev/snd/pcmC0D0p` serves the real 128 KiB HDA DMA ring at offset 0 plus a
  read-only status page at `0x8000_0000`/`0x8200_0000` and a read/write
  control page at `0x8100_0000`/`0x8300_0000` (32-bit/64-bit timespec
  variants).  There is no `SNDRV_PCM_IOCTL_MMAP` in the Linux UAPI; the pages
  are plain mmaps.  The client owns `appl_ptr` in the control page, writes
  the tone directly into the ring (zero copy) and advances `appl_ptr`; the
  audio pump task and every pointer query fold the published span into the
  DMA producer, apply the master copy gain in place and feed the monitor FIFO
  when a capture client is live.  `SNDRV_PCM_IOCTL_CHANNEL_INFO` describes the
  interleaved channel areas.  `REWIND` is bounded by the queued-but-unplayed
  span and zeroes the rewound tail; `FORWARD` commits real silence and is
  `ENOTTY` on RW access (no client-visible pointer).  Capture stays RW-only.
  `make test-audio-mmap` drives a real `libasound.so.2` client through
  `snd_pcm_mmap_writei`, `snd_pcm_rewind/forward` and `snd_pcm_drain` and
  checks the QEMU WAV frequency.  Both substreams remain one hardware stream:
  mmap is a transfer mode on the exclusive playback substream, not extra
  concurrent substreams.
* Devtmpfs policy: each device row's declared mode is applied (the generic
  0644 default is not), so `/dev/audio`, `/dev/audioctl`,
  `/dev/snd/controlC0`, `pcmC0D0p`, `pcmC0D0c` and `timer` are root:root
  0666.  The VFS permission check therefore lets an unprivileged logged-in
  uid open them; ownership stays static and there is no udev, `audio` group,
  POSIX ACL, seat assignment or logind device revocation.
* Control: `CARD_INFO`, `PCM_INFO`, `PCM_NEXT_DEVICE`, `PCM_PREFER_SUBDEVICE`,
  `ELEM_LIST/INFO/READ/WRITE` (with list paging), `SUBSCRIBE_EVENTS` (no
  events), `POWER` and `PVERSION`.  Two elements: `Master Playback Volume`
  (numid 1, 2 x 0..100) and `Master Playback Switch` (numid 2, 2 x boolean).
  The volume programs the codec output amp when the DAC reports gain steps and
  also applies the same percentage as a bounded copy gain, so the control is
  audible on a codec with a mute-only/no amp; the switch drives the codec amp
  mute and the software-mixer master mute together.  That is enough for
  `snd_mixer`/`alsamixer`/`amixer` to see a volume and a mute.  There is no
  capture control, per-stream element, TLV, jack or route control.
* Timer: a 1 ms PIT-backed system timer with `SELECT`, `INFO`, `PARAMS`,
  `STATUS`, `START`, `STOP`, `CONTINUE`, `PAUSE`, `TREAD` and `read(2)`.  It is
  not an HPET/RTC timer and has no slave timers.
* Client proof: `tests/audio/alsa_probe.c` is a normal dynamically linked
  Linux program linked against the host `libasound.so.2`; it opens `default`,
  selects S16_LE/48000/2 RW-interleaved, writes period-sized chunks through
  `SNDRV_PCM_IOCTL_WRITEI_FRAMES`, drains, and reads/writes the Master element
  through the ctl API.  `tests/audio/alsa_test.py` stages the probe, libasound,
  libm, libc, ld.so and a minimal `/disk/etc/alsa-min.conf`
  (`pcm.default`/`ctl.default` -> `hw:0`) into FFS2 and runs it through the
  Linux ABI.  `make test-audio-alsa` captures the HDA output as a QEMU WAV and
  checks 1 kHz at volume 100, 440 Hz at volume 25 (measurably quieter),
  660 Hz at volume 0 (silent), the absence of the 919/404 Hz rate-confused
  bins, the native `/dev/audio` 523 Hz mixer after ALSA release, and the
  `EBUSY` second-open case.  It also runs `alsa-probe capture` through the
  real libasound hw plugin while a native 1 kHz mixer client plays: the
  probe writes 72,000 stereo frames to `/disk/alsa-cap.raw`, the test
  extracts the FFS2 partition from the guest disk image afterwards and
  verifies the raw samples have a non-zero peak/mean, a dominant 1 kHz
  Goertzel bin and an 8x-or-better rejection of the 919 Hz rate-confused
  bin.  A second boot without `intel-hda` proves
  `controlC0`/`pcmC0D0p`/`pcmC0D0c` are absent while `timer` remains, and
  the capture open fails cleanly.
### PulseAudio native protocol and libpulse

**Implemented, Bounded (playback + monitor capture).** `/bin/pulseaudio` is a
native ring-3 server (`user/programs/pulseaudio.rs`,
`user/pulse/{wire,alsa,server}.rs`) speaking the PulseAudio native protocol
over AF_UNIX.  It negotiates protocol v20 and carries PCM in-band (no
SHM/memfd transport), so it does not need a `/dev/shm` mount.

* Transport/auth: AF_UNIX `SOCK_STREAM`, default `/tmp/pulse/native`, 256-byte
  cookie at `/disk/etc/pulse/cookie`; a wrong cookie gets `PA_ERR_ACCESS`.
  `--anonymous` is explicit, never the default.
* Protocol: `AUTH`, `SET_CLIENT_NAME`, server info, sink/source and
  sink-input/source-output enumeration, create/delete playback and record
  streams, in-band PCM memblocks in both directions, playback
  `PA_COMMAND_REQUEST` credits, drain/flush/cork/trigger, sink, source,
  per-playback-stream volume/mute, playback and record latency, subscription
  events and clean `PA_COMMAND_EXIT`.  Unknown commands get
  `PA_ERR_NOTSUPPORTED`.  Record memblocks are sent unsolicited as the
  native v20 protocol specifies (record streams have no client credit
  request).
* Audio: one sink `ferrum_hda`, 48 kHz S16LE stereo, backed by
  `/dev/snd/pcmC0D0p`; server-side linear resampling from 8..192 kHz and
  mono/stereo U8/S16LE/F32LE/S32LE input, an 8192-frame per-stream ring, and
  sink volume/mute through the `/dev/snd/controlC0` `Master Playback Volume`
  element.  The server owns the exclusive playback substream while it has
  playback clients.
* Capture: one monitor source `<sink>.monitor` (default
  `ferrum_hda.monitor`) and the default source, backed by
  `/dev/snd/pcmC0D0c`.  It is the real sink monitor: the kernel loopback
  captures post-gain played frames from this server, libasound or the native
  mixer.  Record streams are S16LE 48 kHz mono or stereo (no server-side
  record resampler), delivered as in-band memblocks.  Source volume/mute are
  applied by the server to the captured samples; source info, source output
  info, lookup/default-source, cork/flush and record latency are implemented.
  The source is not an ADC and exposes no microphone/line-in port.
* Client ABI: `user/pulse-client/` builds `libpulse.so.0` and
  `libpulse-simple.so.0` as Linux-ABI DSOs with `pa_simple_*` and a
  synchronous context/stream subset (connect, server/sink info, create,
  REQUEST-credit write, drain, flush, latency, disconnect).  The QEMU gate
  also runs the host's **real** `libpulse.so.0` / `libpulse-simple.so.0`
  (async `pa_stream`, REQUEST flow, latency, drain) as the full-ABI oracle.
* Gate: `make test-pulse` boots BIOS q35 + `intel-hda`, starts the server, runs
  the real host libpulse client, real `pactl info`/`pactl list sinks short`/
  `pactl list sources short`, `paplay` and `parecord` from pulseaudio-utils,
  and the in-tree library client, then checks the QEMU WAV: 1 kHz/440 Hz
  volume, 660 Hz mute, 44.1 kHz 880 Hz resampling (not 958 Hz), 523/392/294/
  700 Hz, wrong-cookie/unknown-sink negatives, abrupt client EOF reap and
  `PA_COMMAND_EXIT`.  The monitor loop starts real `parecord` on
  `ferrum_hda.monitor`, plays 700 Hz at source volume 100, 500 Hz at 25% and
  400 Hz with the source muted (using real `pactl` while record and playback
  clients are both live), then extracts the raw recording from the guest FFS2
  image and verifies 700 Hz, a ~0.25 amplitude ratio at 500 Hz and a silent
  400 Hz phase.  A real libpulse-simple client and the in-tree
  `libpulse`/`libpulse-simple` record a native 700 Hz tone and verify
  non-zero samples and frequency in-process.  The same gate runs a UEFI boot
  with the server and real libpulse 1 kHz playback (capture is not separately
  exercised there; UEFI shares the same kernel).
* Limits: no SHM/memfd transport, codec ADC/microphone, record resampling,
  module set, cards or more than one sink; no per-source-output volume/mute
  (protocol v22+), per-stream channel remix beyond mono/stereo, timer-based
  scheduling/SRBCHANNEL, D-Bus/logind integration, or physical-hardware
  validation.  The capture gate's monitor loop uses the virtual QEMU HDA
  sink; there is no `module-null-sink` or module-loading emulation, so the
  test topology is a sink-monitor loop rather than a loaded null-sink module.
  `pacat`'s stdin path is not exercised separately; `paplay` and `parecord`
  use the same libpulse stream API.  It is not PulseAudio daemon or
  module-ecosystem parity.

### Unprivileged desktop session access

**Implemented, Bounded (BIOS DM gate).** The ALSA/PulseAudio gates above run
from the serial root shell, so they do not by themselves prove that a logged-in
user can use the audio nodes.  `make test-audio-session` closes that gap:

1. It boots the display-manager image, logs in the fixture account `ferrum`
   through the real libpam `pam_unix` stack, registers the session with
   logind, and starts an installed `audio-session.desktop` descriptor through
   `/bin/session` as uid 1000.
2. `/bin/audiosession` runs as that uid/gid with no privilege transition.  It
   stats `/dev/audio`, `/dev/audioctl`, `/dev/snd/controlC0`,
   `/dev/snd/pcmC0D0p`, `/dev/snd/pcmC0D0c` and `/dev/snd/timer`, asserts
   root-owned 0666, and opens each one.  It then holds playback/capture and
   proves a real second-open `EBUSY` (-16); a second `/dev/audio` open succeeds
   because the native mixer supports shared clients.
3. It starts the native `/bin/pulseaudio` server as uid 1000 and plays
   known tones through the host's real dynamically linked `libpulse.so.0`
   /`libpulse-simple.so.0` client.  After cleanly stopping the server it plays
   through the host's real `libasound.so.2` against
   `/dev/snd/pcmC0D0p`, including the `Master Playback Volume` control and
   timer.
4. `loginctl list-sessions` must show the live uid-1000 session, and QEMU's
   WAV audiodev capture is analysed on the host for frequency, relative
   volume, mute silence and peak.

Measured 2026-12-02 (BIOS q35, `intel-hda`, QEMU WAV, TCG; exit 0, 118 s):
`DM-AUTH-OK user=ferrum uid=1000`, `DM-LOGIND-SESSION id=1 uid=1000`,
`LOGINCTL-SESSIONS count=1`; all six nodes reported `mode=0666 uid=0 gid=0`
and opened; `pcmC0D0p`/`pcmC0D0c` second opens were `EBUSY` -16;
`PULSE-SERVER-READY ... uid=1000 gid=1000`; both Linux probes reported
`uid=1000 gid=1000`.  The 1,751,980-byte WAV (44.1 kHz stereo S16, peak
16382) contained libpulse 1 kHz / 440 Hz at 25% / 660 Hz muted / 523 Hz
`pa_simple` and libasound 880 Hz / 392 Hz at 25% / 294 Hz muted.  Amplitude
ratios: libpulse 0.100 at 25%, mute 0.016; libasound 0.061 at 25%, mute
0.015.  The 25% control is applied in both the codec amp and the PCM copy
gain, so the amplitude is ~6-10% rather than a linear 25%; the gate asserts
"measurably quieter" like the existing audio gates.

Non-claims: this is one BIOS DM gate, not a UEFI DM-audio run; the node
policy is static root:root 0666, not udev/`audio`-group/ACL/seat policy or
logind device revocation; capture remains the sink-monitor loopback, never
an ADC/microphone; QEMU TCG is the only test bench, so there is no
physical-hardware audio claim.

Evidence: `kernel/src/hda.rs` (`PCM_BYTES`, `BDL_ENTRIES`,
`STREAM_FORMAT_48K_S16_2CH`, `alsa_*`, `capture_tap` call sites),
`kernel/src/alsa.rs` (playback/capture ALSA UAPI, `CAP_RING_BYTES`, the
`Master Playback Volume` element), `kernel/src/audio.rs` (`MAX_CLIENTS`,
`CLIENT_FRAMES`, `TARGET_BYTES`, ioctl constants, 250/5000/3000 ms bounds),
`kernel/src/devfs.rs`, `user/pulse/` (source/record protocol),
`tests/audio/audio_test.py` (`make test-audio`), `tests/audio/alsa_test.py`
(`make test-audio-alsa`), `tests/pulse/pulse_test.py` (`make test-pulse`),
`tests/pulse/pulse_monitor.c`, `user/programs/audiosession.rs` and
`tests/audio/session_test.py` (`make test-audio-session`, unprivileged DM
session; evidence `tests/audio/evidence-2026-12-02-session/`).

## Input devices

**Implemented, Bounded.** Input has two consumers: the kernel GUI queue
(`kernel/src/input.rs`, `SYS_INPUT`) and Linux evdev (`kernel/src/evdev.rs`,
`/dev/input/eventN`). Drivers feed both.

| Source | Kernel path | GUI event | evdev node |
|---|---|---|---|
| PS/2 keyboard | IRQ1, `keyboard.rs` | `EV_KEY` | `event0` |
| PS/2 mouse | IRQ12, `mouse.rs` | `EV_MOUSE` relative | `event1` |
| virtio-tablet | PIT-polled `virtio_input.rs` | `EV_MOUSE_ABS` pixels | `event2` |
| USB HID keyboard | PIT-polled `usb.rs` | `EV_KEY` | `event3` |
| USB HID pointer | PIT-polled `usb.rs` | `EV_MOUSE` | `event4` |
| USB HID tablet | PIT-polled `usb.rs` | `EV_MOUSE_ABS` | `event5` |

* The GUI event queue holds 128 fixed `InputEvent` records (10 bytes:
  kind/code/scancode/pressed/buttons/dx/dy). `SYS_INPUT` returns at most 64
  events per call and can block with a timeout.
* PS/2 keyboard/mouse are interrupt-driven (ISA IRQ1/IRQ12 through the
  IOAPIC by default); the serial UART is also IRQ4-driven and feeds the
  console queue. PS/2 packets are three bytes; a zero-motion packet is still
  delivered when the button mask changed.
  The PS/2 Y axis is positive up, matching `EV_MOUSE`; the GUI subtracts it
  from screen Y.
* The virtio-tablet driver (`1af4:1052`, legacy `1af4:1012`) uses event queue
  0, polled at 1 kHz. It consumes `EV_ABS`/`ABS_X`/`ABS_Y`, `EV_KEY`
  (`BTN_LEFT` 0x110, `BTN_RIGHT` 0x111, `BTN_MIDDLE` 0x112) and `EV_SYN`, and
  emits an absolute event only at `SYN_REPORT` after an ABS update. Absolute
  values 0..32767 are scaled by the framebuffer geometry from
  `console::fb_geometry()`, not the text grid. High 64-bit BARs are mapped
  lazily into a kernel-only `PCD|NX` window.
* USB HID uses a small report-descriptor parser for QEMU's absolute tablet and
  a boot-protocol decoder for keyboards/mice. Relative reports go to evdev as
  `REL_X`/`REL_Y` and to the GUI as `EV_MOUSE` (Y inverted); absolute reports
  are normalised to 0..32767 for evdev and to framebuffer pixels for the GUI.
* evdev exposes 6 fixed devices (`MAX_DEVICES = 6`), 64-event rings, 24-byte
  Linux `input_event` records, a monotonic sequence per device and independent
  read cursors per open file description. A reader more than 64 events behind
  skips the overwritten prefix; `SYN_DROPPED` is not emitted. There is no
  udev, libinput, device grab or hotplug daemon. Nodes appear at VFS creation
  time based on the devices present then; USB hotplug changes later opens but
  does not create/remove an existing `/dev/input/eventN` node.
* Bounds: no multitouch protocol, no force feedback, no keyboard LEDs,
  no PS/2 hotplug, no USB isochronous input, no USB3 HID test, no pointer
  acceleration or gesture handling in the kernel.

Evidence: `kernel/src/input.rs` (`EVQ_SIZE`, 10-byte event),
`kernel/src/evdev.rs` (`MAX_DEVICES`, `RING_CAP`), `kernel/src/keyboard.rs`,
`kernel/src/mouse.rs`, `kernel/src/virtio_input.rs`,
`kernel/src/usb_hid.rs`, `tests/linux/evdev_test.py` (`make test-evdev`),
`tests/usb/usb_test.py`, `tests/usb/usb_hub_test.py`.

## Shell-only access versus VFS

Storage media are used through the VFS; the shell commands are diagnostics and
direct-device escape hatches, not a second filesystem interface.

| Interface | Shell-only | Also available through the VFS |
|---|---|---|
| ATA | no dedicated command | `ata0m`…`ata1s`, `mount` |
| AHCI | `ahci info`, `selftest`, `read`, `write` (port/LBA) | `ahciN`, `mount` |
| NVMe | `nvme info`, `read`, `write`, `selftest`, `irq` (LBA) | `nvme0`, `mount` |
| virtio-blk | none | `vdN`, `mount` |
| USB storage | `usb` info, `usb reset`, `usb remove` | `usbN`, `mount` |
| Block inventory | `blk`, `mounts`, `df`, `mount`, `umount` | — |
| Interrupts | `irq`, `nvme irq` | — |
| Audio | none | `/dev/audio`, `/dev/audioctl` char nodes |
| Input | none | `/dev/input/eventN` char nodes |
| DRM/GPU | none | `/dev/dri/card0`, `/dev/dri/renderD128` ioctls |

A direct `nvme write` or `ahci write` changes the medium under any mounted
filesystem and can corrupt it; those commands exist for bring-up diagnostics
and tests, not for normal use.

## Cross-driver limits

* No physical-hardware validation for any driver in this document. QEMU 8.2.2
  TCG is the only test bench; the workspace has no `/dev/kvm`.
* No IOMMU. Every DMA address is a physical address from the PMM and relies on
  firmware leaving the IOMMU off/transparent.
* No hotplug outside USB; no PCIe hotplug, no non-USB device removal, no rescan.
* No driver is SMP-parallel: ring-3 and kernel storage callers are serialised
  by per-driver locks, and every polled driver runs on the BSP.
* No power management, suspend/resume, runtime PM or shutdown-time device
  quiesce beyond flushing filesystems.
* MSI/MSI-X outside NVMe is limited to one shared e1000e NIC vector
  (notification only; packet work is polled). USB, AHCI, ATA, virtio, HDA and
  DRM never request a vector; their queue state is drained by polling.
* No performance claim. The 64 KiB bounce windows, one-command-at-a-time BOT
  state machine, ATA DMA/PIO and polled completion favour bounded memory and
  correctness over throughput.

## Tests

| Target | Scope |
|---|---|
| `make test-fs` | mount/FAT32, AHCI/NVMe scratch mounts, large FFS2 file on `-M pc` |
| `tests/fs/ata_dma_test.py` (manual) | ATA DMA vs `FERRUM_ATA_FORCE_PIO` identical bytes, fsck-clean, regression bound |
| `make test-4kn` | NVMe 4Kn GPT/MBR, FAT32 and FFS2, backup GPT recovery |
| `make test-irq` | NVMe MSI-X, polled fallback, IOAPIC ISA routes (BIOS+UEFI) |
| `make test-virtio-blk` | modern virtio-blk 512/4Kn, FFS2, host fsck (BIOS+UEFI) |
| `make test-virtio-net` | virtio-net transport and stack (see NETWORKING) |
| `make test-net-rtl8139` | BIOS+UEFI RTL8139 DHCP/ping/HTTP, native socket and monitor link flap |
| `make test-net-msix` | BIOS+UEFI e1000e one-vector MSI-X, polled comparison, checksum counters, pcap verification and RX good/bad injection |
| `make test-net-link` | QMP `set_link` down/up for e1000e and virtio-net, TX failure and DHCP recovery |
| `make test-net-vlan` | two NICs on separate user-net subnets, per-interface DHCP/ARP/ICMP/HTTP and route failover; QEMU socket-netdev 802.1Q tag/DHCP/ARP/ping/isolation peer (BIOS+UEFI) |
| `make test-usb` | xHCI HID keyboard/mouse counters and `INPUTTEST OK` |
| `make test-usb-hub` | hub topology, HID/storage behind hubs, hotplug, EBUSY/OFFLINE |
| `make test-usb-storage` | FAT32/GPT/FFS2, 4Kn rejection, 2.25 TiB READ(16) |
| `tests/wifi/run.sh`, `wifi selftest` | AR9271 pure parser/framing matrix and firmware hash; no USB WiFi hardware |
| `make test-usb3` | SuperSpeed root port, BOS, SS BOT, hotplug, USB2 hub unchanged |
| `make test-audio` | HDA stream, 3-client mix, resampling, mutes, WAV analysis |
| `make test-audio-alsa` | `/dev/snd` ALSA UAPI, real libasound client, WAV frequency/volume/mute analysis |
| `make test-audio-mmap` | ALSA mmap playback: real libasound `snd_pcm_mmap_writei`, REWIND/FORWARD, drain, WAV frequency check |
| `make test-audio-session` | DM -> PAM/logind uid 1000, root-owned 0666 nodes, EBUSY, real libpulse + libasound, WAV analysis |
| `make test-pulse` | native PulseAudio server, real libpulse + in-tree client, WAV volume/mute/resample analysis |
| `make test-evdev` | devtmpfs and evdev events from PS/2, virtio and USB HID |
| `make test-virgl` | Mesa virgl EGL/GLES2 3D, host renderer string and pixel readback; SKIP without host virgl/EGL |

The NVMe and AHCI standalone host scripts (`tests/nvme/nvme_test.py`,
`tests/ahci/ahci_test.py`) exist but are not Makefile targets; the gates above
exercise the same drivers.

## Evidence

* `kernel/src/block.rs`, `ata.rs`, `ahci.rs`, `nvme.rs`, `virtio.rs`,
  `drm.rs`, `sysfs.rs`,
  `virtio_blk.rs`, `usb.rs`, `usb_hid.rs`, `hda.rs`, `audio.rs`, `input.rs`,
  `evdev.rs`, `devfs.rs`, `main.rs`, `pit.rs`, `netdev.rs`, `rtl8139.rs`,
  `e1000.rs`, `virtio_net.rs`, `net.rs`.
* `tests/fs/`, `tests/virtio/`, `tests/usb/`, `tests/audio/`,
  `tests/gpu/virgl_probe.c`, `tests/gpu/virgl_test.py`,
  `tests/net/msix_offload_test.py`, `tests/linux/evdev_test.py`,
  `tests/irq/irq_test.py`.
* `Makefile` targets listed above.
