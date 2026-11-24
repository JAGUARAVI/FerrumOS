# ATA bus-master DMA (legacy IDE)

Status: **implemented and tested on QEMU's i440fx PIIX3 IDE model**, with the
existing polled PIO path retained as the validated fallback.  This is not a
claim about physical hardware, AHCI, MSI, NCQ or UDMA transfer-mode
negotiation.

`kernel/src/ata.rs` drives the four legacy IDE positions
(`0x1F0`/`0x3F6` and `0x170`/`0x376`).  It used to be PIO-only.  It now
discovers the IDE controller's PCI bus-master function, enables bus mastering,
and issues `READ DMA` / `WRITE DMA` commands through a bounded PRDT and bounce
buffer.  The device still runs with `nIEN` set and no IRQ handler: completion
and errors are polled from the bus-master status register and the ATA status
register.

## Scope and limits

| Item | Value |
|---|---|
| Controller | PCI class `0x01`/subclass `0x01`, programming interface bit 7 (bus master), bus 0..3, BAR4 I/O |
| Transport | 512-byte logical sectors only (the block layer never registers a non-512-byte ATA disk) |
| Address modes | LBA28, and LBA48 for a drive whose IDENTIFY advertises it and whose capacity needs it |
| DMA buffer | one PRDT page + 16 data pages, all allocated below 4 GiB (`BMIDTP` is 32-bit) |
| Transfer bound | 128 sectors / 64 KiB per DMA command, at most 16 PRDT entries |
| Direction | device-to-memory (`READ DMA`) and memory-to-device (`WRITE DMA`) |
| Completion | polled `BMIDEA`, `BMIDEE` and device `BSY/DRQ/ERR/DF`; no IRQ handler |
| Errors | any DMA error/timeout stops the engine, software-resets the channel and retries the **whole request through PIO** |
| Fallback proof | a test-only `FERRUM_ATA_DMA_FAIL_ONCE` kernel injects one post-DRQ timeout and must recover through PIO |
| Cache | bounce copy for both directions; x86 DMA is cache-coherent, with an `mfence` around the engine handoff |
| 4Kn | refused by the existing block-layer rule; ATA remains a 512-byte transport |
| Mode setup | no `SET FEATURES` transfer-mode negotiation; the firmware-selected DMA mode is used |
| Retries | a request that keeps failing DMA is disabled for that drive after 3 attempts; PIO remains |

PRDT byte-count notes: legacy Bus Master IDE PRD entries carry the actual
byte count (0 means 64 KiB), unlike AHCI's `length - 1` encoding.  The low bit
is reserved and QEMU masks it; every entry here is a whole page or a bounded
tail, so all counts are even.  The EOT bit is set on the last entry.

## Boot-time discovery

`Ata::probe` still probes the legacy task files first.  After a successful
IDENTIFY it:

1. checks IDENTIFY word 49 bit 8 (DMA supported);
2. scans PCI buses 0..3 for class `0x0101` with bus-master programming
   interface bit 7, preferring a function whose channel command BAR matches
   `0x1F0`/`0x170`;
3. reads BAR4 (I/O space) and uses `BAR4 + channel * 8`;
4. enables PCI I/O decoding and `COMMAND_BUS_MASTER`, and verifies the bit
   stuck;
5. allocates 17 pages with `pmm::alloc_zeroed_page_below(4 GiB)`; if any page
   is unavailable it frees the partial run and stays on PIO;
6. stops any stale engine and clears the bus-master error/interrupt bits.

The boot log states the result, for example:

```
  ata0m: bus-master DMA enabled (BAR 0xc000, 64 KiB bounce, LBA48)
  ata0m: first DMA read ok (lba=..., 8 sectors)
```

or one of:

```
  ata0m: DMA disabled at build time (PIO only)
  ata0m: DMA unavailable (no PCI bus-master BAR); PIO only
  ata0m: DMA unsupported by drive; PIO only
  ata0m: DMA unavailable (no <4 GiB pages); PIO only
```

A build-time test knob, `FERRUM_ATA_FORCE_PIO=1`, compiles the DMA path out
while leaving everything else identical.  It is only used by the A/B benchmark;
normal images never set it.

## Command sequence

For each bounded chunk:

1. wait for `BSY=0`;
2. select the drive (LBA28 carries bits 24..27 in Device/Head; LBA48 uses
   `0x40 | drive << 4`);
3. write the PRDT physical base to `BMIDTP` (offset +4);
4. clear `BMIDEE`/`BMINT` by writing `0x06` to `BMIS` (offset +2);
5. write the direction bit (offset +0), then direction | start;
6. program the task file: for LBA48 the high-order bytes (features/count/LBA
   3..5) are written before the low bytes; issue `0xC8`/`0xCA` (LBA28) or
   `0x25`/`0x35` (LBA48);
7. poll until the engine is inactive (`BMIDEA=0`) and the device is neither
   `BSY` nor `DRQ`, or until `BMIDEE`/`ERR`/`DF`/timeout;
8. stop the engine and clear the status bits;
9. on success copy between bounce pages and the caller (reads copy after the
   command, so a failed read never exposes partial DMA data).

A write request ends with `FLUSH CACHE` (`0xE7`, or `0xEA` on an LBA48 drive)
and the existing reset/retry policy, so a successful `write_sectors` still
means the data reached QEMU's backing file.

## Failure and fallback

A DMA timeout, bus-master error, task-file error or device fault stops the
engine, records the error through the existing bounded `ata` logger, performs
the existing ATA software reset (SRST), and then runs the **entire** request
through the PIO path.  A failed read has not copied any bytes out of the
bounce pages; a failed write is rewritten from the caller's buffer.  If three
DMA requests fail on one drive, that drive stops attempting DMA and logs
`DMA failed 3 times; continuing with PIO only`.

The channel lock serialises both drives on one IDE channel, because the
bus-master registers and PRDT base are shared by the master/slave pair.  The
per-drive lock still serialises a single device's task file.

## Verification

`tests/fs/ata_dma_test.py` builds two kernels from the same source (default
DMA and `FERRUM_ATA_FORCE_PIO=1`), boots the same host-generated 192 MiB FFS2
image with a 64 MiB deterministic file, and runs a static Linux-ABI probe
(`tests/fs/ata_dma.c`) that:

* reads the file cold in 1 MiB chunks and checks every byte against the
  `ffs2-write` pattern (`byte[i] = (i * 31 + seed) & 0xff`);
* prints per-pass `CLOCK_MONOTONIC` nanoseconds, MiB/s and FNV-1a;
* overwrites the whole file with a second deterministic seed and `fsync`s it.

After every boot the partition is extracted and checked independently with
`fsck.ffs2 --check`, `ffs2-read stat` and `ffs2-read cat | sha256`.  The test
requires the two modes to produce identical read/write FNV values and host
SHA-256, and requires the DMA path to be measurably faster.

Command:

```sh
PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
QEMU_SLOT_DIR=/tmp/ferrum-qemu-slots-atadma \
    python3 tests/fs/ata_dma_test.py
```

The PIO-only kernel is built once into `build/ata-dma-pio-target` and cached;
`--pio-kernel build/ata-dma-kernel-pio.bin` reuses it.  The same target directory
also builds a third kernel with `FERRUM_ATA_DMA_FAIL_ONCE=1`, which makes the
first accepted DMA command report a timeout after the drive asserts DRQ and
before the engine starts.  That boot must show the `dma read ... error=Timeout`
fallback marker, reset, read the same file correctly through PIO, resume DMA on
the next command, and leave the image byte-identical/fsck-clean.  This is a
test-only compile-time knob (`--fallback-kernel` reuses a saved binary).

### Measured numbers

<!-- refreshed after the final benchmark run -->
TBD.

## Other gates

The default kernel is exercised by `make test-fs`, `make test-ffs2` and
`make test-largefile`, all of which boot `-M pc` with `if=ide` disks and mount
FerrumFS/FFS2/FAT32 through the ATA driver.  `make test-bios`/`make test-uefi`
use q35, where the disk is attached to AHCI; those gates cover boot integrity,
not this driver.

## Non-claims

* No physical-hardware validation, no UDMA/multiword mode negotiation, no
  cable detection, no 80-wire handling.
* No IRQ-driven completion, MSI, NCQ, command queueing, hotplug, port
  multipliers, ATAPI, or secondary-channel-specific tuning.
* No AHCI/SATA parity; `kernel/src/ahci.rs` is a separate driver with its own
  PRDT/command-list path.
* No 4Kn ATA: a 4096-byte-logical-sector device must use AHCI/NVMe/USB paths.
* LBA48 is code-complete and exercised by the high-LBA phase of the test;
  the public sector API remains `u32`, so a single ATA disk is capped at
  2^32-1 sectors (2 TiB) even though the task file supports 48-bit LBAs.
