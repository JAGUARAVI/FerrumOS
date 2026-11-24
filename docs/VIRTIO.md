# virtio 1.0 PCI: block and network drivers

Status: **M1, tested on QEMU 8.2.2 (BIOS and UEFI, TCG)**.  This document
describes the modern virtio PCI transport in `kernel/src/virtio.rs`, the
virtio-blk driver in `kernel/src/virtio_blk.rs`, and the virtio-net driver in
`kernel/src/virtio_net.rs`.  It states the tested evidence and the remaining
gaps explicitly; the drivers are not a claim of virtio 1.2 parity or of
physical-hardware validation.

## 1. Scope

| Area | Implemented | Tested |
| --- | --- | --- |
| Transport | modern virtio PCI capabilities, common/notify/ISR/device cfg | QEMU q35 |
| Features | ACK/DRIVER/FEATURES_OK/DRIVER_OK, VERSION_1 required | QMP + serial |
| Split rings | descriptor/avail/used, 4 KiB PMM pages, used-ring polling | blk + net |
| virtio-blk | read/write/flush, 512 B and 4 Kn logical sectors, `vd0` | FFS2 mount/read/write/persistence |
| virtio-net | RX/TX queues, MAC, link status, polled stack integration | DHCP, ICMP, TCP/HTTP, IPv6 loopback |
| Recovery | full device reset + bounded re-init (max 2), one re-issue, offline on failed reset | normal path + no-timeout assertion; not fault-injected |
| Interrupts | **none** — polled, no MSI/MSI-X vector requested | QMP shows no vector use |
| Hotplug | **none** | — |

## 2. Device discovery and IDs

The driver accepts only the **modern** virtio PCI IDs:

| Function | Modern ID | Transitional ID (accepted only with modern caps) |
| --- | --- | --- |
| virtio-net | `0x1041` | `0x1000` |
| virtio-blk | `0x1042` | `0x1001` |

The Linux/QEMU legacy IDs are not linear in the virtio device-type number:
network is `0x1000`, block is `0x1001`.  Pure legacy devices
(`disable-modern=on`) expose the legacy I/O BAR and no modern capabilities;
they are **rejected** with a boot-log line rather than programmed through
I/O ports.  This is deliberate: no legacy fallback is implemented or claimed.

`Transport::probe` walks the PCI capability list.  The QEMU q35 list is not
sorted by offset (MSI-X at `0x98`, virtio caps at `0x84`), so the walk follows
`cap_next` without assuming increasing offsets and rejects self-loops.  It
requires `VIRTIO_PCI_CAP_COMMON_CFG` and `VIRTIO_PCI_CAP_NOTIFY_CFG`, and
accepts optional ISR and device-config capabilities.  Every capability is
bounds-checked against its BAR size before use.

QEMU q35 under SeaBIOS places the modern virtio BAR (BAR4, 64-bit
prefetchable, 16 KiB) at `0xfe000000`, inside the 64 GiB identity map.  Under
OVMF/UEFI the same BAR is placed at `0xc000000000` (768 GiB), so the UEFI
tests exercise the high-window path, not just the identity path.  The
transport maps such a BAR page by page into the kernel-only window at
`0xFFFF_C080_0000_0000` (PML4 slot 385), with `PRESENT|WRITE|PCD|NX`
supervisor PTEs.  Each BAR gets a 1 MiB sub-slot inside the 16 MiB per-device
window, so six BARs cannot overlap the next device; BARs larger than 1 MiB are
rejected.  Slot 385 is inside the 384..=394 range copied into every Linux task
PML4 by `linux.rs`; the previous C6 base (`0xFFFF_C600...`, PML4 index 396)
was outside that copy and faulted at common-config offset `0x14` when a Linux
task issued block I/O under UEFI.  e1000/xHCI/NVMe/AHCI/virtio-gpu/input/HDA
use slots 384/386/388/390/392/394; virtio uses the free slot 385 with a 4 GiB
stride per device (block devices 0..3, net at slot 8).  The first and last
window PML4 indexes are asserted at compile time.

Both mappings are covered by the tests: BIOS uses the identity map (BAR at
`0xfe000000`), UEFI uses the high PCD/NX mapping (BAR at `0xc000000000`).
Physical hardware with a BAR above the 64 GiB identity ceiling otherwise
remains unvalidated.

The PCI command register is set to memory-decode + bus-master before any MMIO
access.  No I/O BAR is touched.

## 3. Common configuration and feature negotiation

The common configuration layout used is the virtio 1.1 one:

| Offset | Register |
| --- | --- |
| `0x00/0x04` | device feature select/value |
| `0x08/0x0c` | driver feature select/value |
| `0x10` | MSI-X config vector (written `0xffff`) |
| `0x12` | num queues |
| `0x14` | device status |
| `0x16` | queue select |
| `0x18` | queue size |
| `0x1a` | queue MSI-X vector (written `0xffff`) |
| `0x1c` | queue enable |
| `0x1e` | queue notify offset |
| `0x20/0x28/0x30` | desc / avail / used physical addresses |

The reset handshake writes status 0, waits for the device to read back 0
(100 ms TSC bound), then sets ACKNOWLEDGE, DRIVER, reads the device feature
pages, writes the masked driver features, sets FEATURES_OK, verifies that the
device kept FEATURES_OK, programs the queues, and finally sets DRIVER_OK.
`VIRTIO_F_VERSION_1` (feature bit 32) is mandatory; a device that does not
offer it is failed instead of being driven with legacy semantics.

Negotiated features:

* common: `VIRTIO_F_VERSION_1`
* virtio-blk: `VIRTIO_BLK_F_FLUSH`, `VIRTIO_BLK_F_BLK_SIZE`, and
  `VIRTIO_BLK_F_RO` when offered
* virtio-net: `VIRTIO_NET_F_MAC`, `VIRTIO_NET_F_STATUS`

Nothing else is negotiated.  In particular the drivers do **not** negotiate
`VIRTIO_RING_F_EVENT_IDX`, `VIRTIO_RING_F_INDIRECT_DESC`,
`VIRTIO_F_RING_PACKED`, `VIRTIO_F_ACCESS_PLATFORM`, `VIRTIO_NET_F_MRG_RXBUF`,
checksum/TSO/GSO offloads, VLAN, control queues or multi-queue.

## 4. Split virtqueue memory

Every ring is a separate **4 KiB-aligned, physically contiguous PMM page**
allocated with `pmm::alloc_zeroed_page()`:

| Structure | Size for 256 entries | Notes |
| --- | --- | --- |
| descriptor table | 4096 B (16 B/entry) | `addr,len,flags,next` |
| available ring | 516 B | flags, idx, `ring[256]` |
| used ring | 2052 B | flags, idx, `(id,len)[256]` |

The drivers bound queue sizes: virtio-blk uses queue size 8, virtio-net uses
64 RX and 64 TX descriptors.  The descriptor/avail/used addresses are written
before `queue_enable`, because QEMU latches them at the 0→1 transition.

The available ring is published with `fence(SeqCst)` between the ring entry
and the index update, then the queue index is written to
`notify + notify_off * notify_multiplier`.  Completion is detected by polling
the used-ring index; there is no interrupt handler and no MSI-X vector.  A
used-index jump larger than the queue size is resynchronised rather than
walked for up to 65,536 iterations.

MMIO accesses use volatile reads/writes.  Timeouts use the calibrated TSC; the
drivers are brought up after `pit::calibrate_tsc()`.

## 5. virtio-blk

### 5.1 Request chain

One synchronous request is issued at a time, protected by an IRQ-safe spin
lock:

```
desc 0: struct virtio_blk_req { type, reserved, sector }   16 B  (device read)
desc 1: data buffer (0..64 KiB)                            device read for OUT,
                                                           device write for IN
desc 2: status byte (0 ok, 1 io error, 2 unsupported)      1 B   (device write)
```

`type` is 0 (`IN`), 1 (`OUT`) or 4 (`FLUSH`).  `desc 0` has
`VIRTQ_DESC_F_NEXT`; `desc 1` has `NEXT` and, for reads, `WRITE`; the status
descriptor has `WRITE` and terminates the chain.  A flush uses the header and
the status byte only.

Data is copied through a physically contiguous 64 KiB bounce buffer, so the
block layer may hand the driver any kernel virtual address and the virtio DMA
address is always a valid physical address.  Reads zero the bounce buffer
first, and only copy back after status 0.

### 5.2 Sector geometry

The virtio `capacity` field is always in **512-byte units**.  The driver
reads `blk_size` from device config offset 20 when `VIRTIO_BLK_F_BLK_SIZE` is
negotiated.  Only 512 and 4096 are accepted:

* 512-byte device: `sector_size = 512`, `sectors = capacity`.
* 4 Kn device: `sector_size = 4096`, `sectors = capacity / 8`; a capacity not
  divisible by 8 is rejected.  Request `sector` fields are still in 512-byte
  units (`lba * 8`), as required by the virtio block protocol.

The block layer receives `(sectors, sector_size)` and handles MBR/GPT
partition LBAs in the device's logical sectors, matching AHCI/NVMe 4 Kn
semantics.  FFS2's 4 KiB blocks therefore map one-to-one on a 4 Kn virtio
disk.

### 5.3 Block-layer and VFS integration

`block::init()` calls `virtio_blk::init()` before enumerating devices.  Each
probed function is registered through the normal `add_device` path as
`vd0`, `vd1`, ... with its real geometry and read-only flag.  The existing
`scan_device` path reads LBA 0 through the driver and decodes MBR/GPT; no
parallel partition parser was added.  The VFS mount table then mounts FFS2 or
FAT32 exactly as for ATA/AHCI/NVMe.

The drivers perform one probe read of LBA 0 before registration, so a broken
descriptor chain cannot look like a zero-capacity disk.  The boot line is:

```
virtio-blk: vd0 at PCI 00:02.0 262144 sectors x 512 B, flush=1 ro=0 probe=ok
```

or, for 4 Kn:

```
virtio-blk: vd0 at PCI 00:02.0 32768 sectors x 4096 B, flush=1 ro=0 probe=ok
```

The existing shell commands are sufficient to inspect it: `blk` prints
`vd0 ... (512-byte LBA)` or `(4Kn)` and the MBR/GPT volumes; `mount ffs2
vd0:1 /mnt/vd` mounts it.  No separate `virtio` shell command was added.

### 5.4 Flush and read-only

`VIRTIO_BLK_F_FLUSH` is negotiated; `sync` reaches a real flush request.  If a
device does not offer the feature, `flush` returns success because there is no
cache command to send.  A device that offers `VIRTIO_BLK_F_RO` is registered
read-only and writes are rejected with `BlockError::ReadOnly` before a request
is built.

A virtio-blk write is *not* followed by an implicit flush: `flush()` is the
block layer's only barrier primitive, and FFS2 calls it at its data, metadata
and superblock phases.  ATA PIO, AHCI (`FLUSH CACHE EXT`) and NVMe (`FLUSH`)
implement the same split; before that split each driver flushed per transfer
(virtio-blk already did not), and AHCI's `flush()` silently did nothing.

### 5.5 Timeout, reset and bounded re-issue

A completion is bounded by `REQUEST_MS` (10 s wall clock, PIT primary and a
clamped TSC fallback).  On timeout the driver logs the request LBA/count/type
together with the live used/last/avail indices, queue size and device status,
then runs a full reset/feature/queue handshake before any descriptor is
reused.

If that handshake succeeds, the same request is re-issued **once** with the
same LBA and payload (reads, writes and flushes are idempotent at this layer).
A second timeout is reported to the block layer instead of looping.  If any
step of the recovery handshake fails (reset, feature negotiation, queue
setup), the device is marked offline and its queue is emptied: a
half-programmed device with freed ring pages must never be used for another
request, which previously could fault on the null avail ring or wait forever
on a disabled queue.  The consecutive-recovery budget is two, and any
successful request clears it, so a long browser run cannot be disconnected by
two unrelated transient timeouts.  `make test-virtio` asserts that an 8 MiB
sequential Linux read needs neither the timeout nor the offline path.

## 6. virtio-net

### 6.1 Queues and frames

Queue 0 is RX, queue 1 is TX, 64 descriptors each.  RX descriptors are
pre-posted with 2048-byte writable buffers.  The modern virtio-net header is
**12 bytes**: 10 bytes of `virtio_net_hdr` plus `num_buffers`.  QEMU's
`virtio_net_set_mrg_rx_bufs(..., version_1=1, ...)` selects the 12-byte modern
size even when `VIRTIO_NET_F_MRG_RXBUF` is not negotiated; `num_buffers` is
then unused.  The 10-byte legacy header is not used.

TX copies the header and Ethernet frame into one 2048-byte buffer and submits
one descriptor.  The driver waits (250 ms TSC bound) for that descriptor's
used entry, so a wedged TX queue returns `NetError::Timeout` instead of
silently reusing a live descriptor.  The bound is deliberately much longer
than a normal TCG completion to avoid a spurious reset when the host is
heavily loaded.  RX returns the first frame from the used ring per call; the
network stack already loops `poll()` up to 32 times per drain.

The MAC is read from device config offset 0 when `VIRTIO_NET_F_MAC` is
negotiated, in the standard 6-byte order.  Link status is bit 0 of the u16 at
device config offset 6 when `VIRTIO_NET_F_STATUS` is negotiated.  If a device
does not offer a usable MAC, a locally administered address is derived and the
fallback is logged; QEMU always offers `VIRTIO_NET_F_MAC`.

### 6.2 Stack integration

`kernel/src/net.rs` now has a small `Nic` enum (`E1000` or `Virtio`).  The
existing polled Ethernet/IPv4 stack, DHCP client, ARP cache, ICMP, UDP, TCP,
DNS resolver and socket table are unchanged above that wrapper.  `net::init`
prefers e1000 when both NICs are present, preserving existing behaviour, and
falls back to virtio-net.  `net::poll`, `link_up`, `netinfo`, ARP/IP/TCP send
paths and the DHCP/ping/HTTP commands all go through the wrapper.

The DHCP DISCOVER and ARP request are generated by the same code as the e1000
path; only the frame transport differs.  IPv6 remains loopback-only in this
tree (no NDP/SLAAC/external IPv6) and is unaffected by the NIC wrapper.

### 6.3 Reset and bounded recovery

`Transport::begin` performs a full device reset.  On a device-reported
`NEEDS_RESET`/`FAILED` status, or a TX timeout, the net driver re-runs the
reset/feature/queue handshake and re-posts all RX buffers, up to two times per
boot.  The block driver has the same path, resets before reusing a descriptor
after a timeout, re-issues the timed-out request once after a successful
reset, and marks the device offline when the reset handshake itself fails (see
5.5).  The old queue pages are released and reprogrammed during a block
recovery; the net queue pages are not freed during a recovery (the code is
deliberately bounded to two recoveries per device), so a pathological device
cannot cause unbounded memory growth.  This path is implemented but **not
fault-injected** by the tests; the tests prove the normal DRIVER_OK path, the
absence of timeouts during an 8 MiB read, and QMP reports `broken: false`.

## 7. Tests and evidence

### 7.1 Commands

```sh
make test-virtio-blk   # BIOS 512, BIOS 4Kn, UEFI 512; FFS2 + host fsck
make test-virtio-net   # BIOS + UEFI; DHCP, ping, HTTP, ping6 ::1 + QMP
```

QEMU is q35, TCG (no `/dev/kvm` on this host), one vCPU.  The tests run QEMU
sequentially and shut each guest down before the next boot.  The virtio
devices are explicitly modern-only:

```
-device virtio-blk-pci,drive=vd0,disable-legacy=on
-device virtio-blk-pci,drive=vd0,disable-legacy=on,logical_block_size=4096,physical_block_size=4096
-device virtio-net-pci,netdev=n0,disable-legacy=on
```

### 7.2 virtio-blk PASS evidence

`make test-virtio-blk` printed **46 PASS, 0 FAIL** and
`VIRTIO-BLK-ALL-PASS`.  Representative lines from `build/virtio-blk.log`:

```
PASS virtio-blk 512 bios: modern PCI marker and geometry (262144x512)
PASS virtio-blk 512 bios: feature negotiation + probe DMA read
PASS virtio-blk 512 bios: block layer registers vd0 geometry
PASS virtio-blk 512 bios: MBR volume vd0:1 scanned
PASS virtio-blk 512 bios: FFS2 mounted read-write through VFS
PASS virtio-blk 512 bios: read prepared host file
PASS virtio-blk 512 bios: VFS write issued
PASS virtio-blk 512 bios: sync flushed without errors
PASS virtio-blk 512 bios: QMP confirms modern features (VERSION_1/FLUSH/BLK_SIZE)
PASS virtio-blk 512 bios: QMP status DRIVER_OK, not broken, no NEEDS_RESET
PASS virtio-blk 512 bios: QMP split queue used ring advanced (used-idx=79)
PASS virtio-blk 512 bios: host fsck clean + exact host read-back
PASS virtio-blk 512 bios: host directory listing contains virtio.txt
PASS virtio-blk 512 bios: host ffs2-write accepted image
PASS virtio-blk 512 bios: file persisted across reboot
PASS virtio-blk 4kn bios: modern PCI marker and geometry (32768x4096)
...
PASS virtio-blk 4kn bios: host fsck clean + exact host read-back
PASS virtio-blk 512 uefi: QMP split queue used ring advanced (used-idx=79)
PASS virtio-blk 512 uefi: BAR mapped through the supervisor PCD/NX high window
PASS virtio-blk 512 uefi: host ffs2-write accepted image
SUMMARY: 46 PASS, 0 FAIL
VIRTIO-BLK-ALL-PASS
```

The host verifier extracts the FFS2 partition from the 128 MiB disk image,
runs `fsck.ffs2 --check`, reads `/virtio.txt` with `ffs2-read cat` and compares
the exact bytes, checks the directory listing, then runs `ffs2-write` on a
copy and re-runs fsck.  Host evidence files:

* `build/virtio-blk-512-bios-host.log`
* `build/virtio-blk-4kn-bios-host.log`
* `build/virtio-blk-512-uefi-host.log`
* QEMU serial stderr: `build/virtio-blk-{bios,uefi}-{512,4kn}-qemu.log`
* Prepared disks: `build/virtio-blk/disk-512.img`,
  `build/virtio-blk/disk-4kn.img`, `build/virtio-blk/disk-uefi.img`
  (sparse 128 MiB files) and the extracted partitions
  `build/virtio-blk/512-bios-after.img`,
  `build/virtio-blk/4kn-bios-after.img` and
  `build/virtio-blk/512-uefi-after.img`.

QMP evidence is in `build/virtio-blk.log` as `### qmp ...` sections.  The
QMP check asserts `VIRTIO_F_VERSION_1`, `VIRTIO_BLK_F_FLUSH`,
`VIRTIO_BLK_F_BLK_SIZE`, `VIRTIO_CONFIG_S_DRIVER_OK`, no `NEEDS_RESET`,
`broken: false`, queue size 8 and `used-idx > 0`.

### 7.3 virtio-net PASS evidence

`make test-virtio-net` printed **31 PASS, 0 FAIL, 0 WARN** and
`VIRTIO-NET-ALL-PASS`.  Representative lines from `build/virtio-net.log`:

```
PASS virtio-net bios: modern PCI probe and boot marker
PASS virtio-net bios: device MAC and link-up status
PASS virtio-net bios: net command reports link and static IPv4
PASS virtio-net bios: MAC and RX/TX counters visible
PASS virtio-net bios: DHCP DISCOVER/OFFER/REQUEST/ACK lease
PASS virtio-net bios: lease reflected in net state
PASS virtio-net bios: ICMP echo 3/3 over virtio RX/TX
PASS virtio-net bios: TCP/HTTP 200 through the polled stack
PASS virtio-net bios: host HTTP server observed the guest request
PASS virtio-net bios: IPv6 loopback unaffected (3/3 ICMPv6)
PASS virtio-net bios: final counters rx=12 tx=13
PASS virtio-net bios: QMP guest features are VERSION_1/MAC/STATUS
PASS virtio-net bios: no mergeable-RX/checksum/TSO features claimed
PASS virtio-net bios: QMP DRIVER_OK, not broken, no NEEDS_RESET
PASS virtio-net bios: QMP RX used-idx=12 TX used-idx=13
...
PASS virtio-net uefi: QMP RX used-idx=11 TX used-idx=12
PASS virtio-net uefi: BAR mapped through the supervisor PCD/NX high window
SUMMARY: 31 PASS, 0 FAIL, 0 WARN
VIRTIO-NET-ALL-PASS
```

The host HTTP server (`127.0.0.1`, ephemeral port, reached by the guest as
`http://10.0.2.2:<port>/`) observed `GET / HTTP/1.1` and the guest printed
`FERUM-VIRTIO-NET-OK`.  The test also runs `ping6 ::1` to show IPv6 loopback is
not disturbed by the NIC wrapper.  Evidence: `build/virtio-net.log`,
`build/virtio-net-{bios,uefi}-qemu.log`.

QMP asserts the guest feature set is exactly VERSION_1/MAC/STATUS (no
MRG_RXBUF, CSUM, GSO/TSO), `broken: false`, DRIVER_OK without NEEDS_RESET, and
both 64-entry queues have advanced used indices.

## 8. Regression gates run for this milestone

| Gate | Result |
| --- | --- |
| `make test` | 23/23 BIOS, 23/23 UEFI |
| `make test-fs` | all suites PASS |
| `make test-ffs2` | snapshot suite 53 PASS, 0 FAIL; earlier FFS2 suites PASS |
| `make test-net` | e1000 DHCP/ping/HTTP/DNS PASS |
| `make test-linux` | ABI and IPC suites PASS |
| `make verify` | 21/21 checks on BIOS and UEFI images |
| `make test-virtio-blk` | 46 PASS, 0 FAIL |
| `make test-virtio-net` | 31 PASS, 0 FAIL, 0 WARN |

The kernel link bound was re-checked after the drivers were added:
`__kernel_start = 0x01000000`, `__stack_top = 0x01546000` (21.3 MiB), below the
linker's 80 MiB `__kernel_start + 0x04000000` bound.

## 9. Explicit gaps

These are **not** implemented and must not be claimed:

* No hotplug/add/remove.  Devices are probed once during boot.
* No multiple virtqueues per device, no multi-queue RX/TX, no MSI-X vector
  steering, no per-queue interrupts.  All I/O is polled from the existing
  polled stack/block callers.
* No packed virtqueues, no indirect descriptors, no `VIRTIO_RING_F_EVENT_IDX`,
  no queue reset feature, no in-order completion feature.
* No mergeable RX buffers (`MRG_RXBUF`), no checksum/TSO/GSO/UFO offloads, no
  VLAN filtering, no control virtqueue, no SR-IOV, no vhost/vDPA, no
  `ACCESS_PLATFORM`/IOMMU (the drivers program physical addresses).
* No legacy I/O BAR programming.  Transitional devices are used only through
  their modern capabilities; `disable-modern=on` devices are rejected.
* No Windows/Linux guest interoperability test and no virtio conformance
  suite.  The opposite direction (FerrumOS as a virtio guest) is all that is
  tested.
* No physical-hardware validation.  QEMU 8.2.2 on q35 is the only test bench;
  real-device BAR placement, cache attributes, IOMMU and interrupt routing are
  untested.
* Recovery is a full reset, bounded to two per device; it is not
  fault-injected and the old queue pages are not reclaimed.
* The kernel shell's `net` command still prints the historical `net: e1000`
  label for any NIC because `kernel/src/shell.rs` was outside this change's
  file scope.  The authoritative driver line is the boot log
  `net: virtio-net at PCI ...`; `net` counters and addressing are NIC-agnostic
  and tested.
* FFS2 is the only filesystem exercised over virtio-blk in these tests.
  FAT32 shares the same block-layer `VolumeDevice` path and is covered by
  `make test-fs` on ATA/AHCI/NVMe, but not over virtio in this milestone.

## 10. Source map

| File | Role |
| --- | --- |
| `kernel/src/virtio.rs` | modern PCI capability parser, MMIO mapping, status/feature handshake, split-queue primitives, notify, used polling, timeouts |
| `kernel/src/virtio_blk.rs` | request chain, bounce DMA, 512/4Kn geometry, flush, recovery, `vdN` registration data |
| `kernel/src/virtio_net.rs` | RX/TX queues, 12-byte modern header, MAC/link config, stack wrapper, recovery |
| `kernel/src/block.rs` | `DeviceKind::VirtioBlk`, MBR/GPT scan, VFS volume path |
| `kernel/src/net.rs` | `Nic` enum wrapping e1000/virtio-net without changing the IPv4 stack |
| `kernel/src/pci.rs` | 64-bit BAR sizing fix (both BAR halves must be written with all ones) |
| `tests/virtio/virtio_testlib.py` | QEMU/serial/QMP and FFS2 host-tool helpers |
| `tests/virtio/virtio_blk_test.py` | 512/4Kn/UEFI block scenarios |
| `tests/virtio/virtio_net_test.py` | DHCP/ping/HTTP/IPv6 + QMP network scenarios |
