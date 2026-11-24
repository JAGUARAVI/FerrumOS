# ATA bus-master DMA (legacy IDE)

Status: **core implemented and functionally verified on QEMU's i440fx PIIX3
IDE model**, with the existing polled PIO path retained as the validated
fallback.  The DMA read/write path is byte-identical to PIO and fsck-clean.
A 4-round same-workload A/B on an idle host measured **read 1.05x, write
1.15x**; a 4-round rerun of the source branch itself measured **1.00x read,
0.97x write**.  The earlier 1.17x-1.84x write ratios were taken while the host
was heavily loaded and did **not** reproduce, so this document does not claim
a speedup.  The injected-failure fallback phase passed on the merged tree
(one injected post-DRQ timeout, SRST recovery, whole request through PIO, DMA
resumed on the next command, identical bytes and clean fsck).  The LBA48
high-offset phase (128 GiB) also passed after splitting the per-direction
"first LBA48" marker: high-LBA reads and writes both ran `READ/WRITE DMA EXT`,
matched the LBA28 FNV and post-write SHA-256, and left fsck clean.  This is
not a claim about physical hardware, AHCI, MSI, NCQ or UDMA transfer-mode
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
| Fallback proof | a test-only `FERRUM_ATA_DMA_FAIL_ONCE` kernel injects one post-DRQ timeout; merged-tree run recovered through PIO and resumed DMA |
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

`write_sectors` does **not** issue a per-transfer `FLUSH CACHE`.  A barrier is
a property of the caller's commit protocol: FFS2 calls `flush()` explicitly
between its data, metadata and superblock phases (`ffs2_rw/commit.rs`), and
the block layer's `flush()` reaches `ATA FLUSH CACHE` (`0xE7`, or `0xEA` on an
LBA48 drive).  This matches the storage/FFS2 milestone that removed per-write
flushes; adding one back here would only multiply device-cache round trips
without adding durability.

## Failure and fallback

A DMA timeout, bus-master error, task-file error or device fault stops the
engine, records the error through the existing bounded `ata` logger, performs
the existing ATA software reset (SRST), and then runs the **entire** request
through the PIO path.  A failed read has not copied any bytes out of the
bounce pages; a failed write is rewritten from the caller's buffer.  If three
DMA requests fail on one drive, that drive stops attempting DMA and logs
`DMA failed 3 times; continuing with PIO only`.

The merged tree was tested with `FERRUM_ATA_DMA_FAIL_ONCE=1`: one accepted
DMA read reported a timeout before the engine started, the boot log showed the
bounded `dma read ... error=Timeout` report, the driver reset the channel,
read the same 8 MiB file correctly through PIO, and the next DMA command
succeeded.  The extracted image was fsck-clean and byte-identical.  This is
recovery evidence, not a fault-injection proof for every error class.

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
SHA-256.  It fails on a DMA regression worse than 5% and otherwise prints the
measured ratio; a gain below 1.10x is explicitly informational.  The PASS line
deliberately says "stays within the regression bound", not "faster".  Do not
read the printed ratio as a hardware claim: the same workload, image and host
run both modes, and host load moves the ratio by tens of percent.

Command:

```sh
PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
QEMU_SLOT_DIR=/tmp/ferrum-qemu-slots-atadma \
    python3 tests/fs/ata_dma_test.py
```

The PIO-only kernel is built once into `build/ata-dma-pio-target` and cached;
`--pio-kernel build/ata-dma-kernel-pio.bin` reuses it.  `--lba48` adds the
128 GiB high-offset phase and `--fallback` builds the
`FERRUM_ATA_DMA_FAIL_ONCE=1` variant, which makes the first accepted DMA
command report a timeout after the drive asserts DRQ and before the engine
starts.  That boot must show the `dma read ... error=Timeout` fallback marker,
reset, read the same file correctly through PIO, resume DMA on the next
command, and leave the image byte-identical/fsck-clean.  Both extra phases are
opt-in; both passed on the merged tree (see below).

### Measured numbers

Host: QEMU 8.2.2, `-M pc` (i440fx PIIX3), TCG, 1 GiB guest, no `/dev/kvm`.
Guest time is `CLOCK_MONOTONIC` around the syscall loop only.

Core A/B, 8 MiB `/bench.bin`, one pass per boot.  The first two runs were on
a loaded host and are retained only as the historical branch measurement; they
are **not** reproducible.  The test gates only against a >5% regression and
prints the ratio; it does not force a speedup.

| Run | Read DMA | Read PIO | Read ratio | Write DMA | Write PIO | Write ratio |
|---|---:|---:|---:|---:|---:|---:|
| 1 | 285,000,000 ns (28.07 MiB/s) | 331,000,000 ns (24.17 MiB/s) | **1.16x** | 80,000,000 ns (100.00 MiB/s) | 147,000,000 ns (54.42 MiB/s) | **1.84x** |
| 2 | 273,000,000 ns (29.30 MiB/s) | 273,000,000 ns (29.30 MiB/s) | **1.00x** | 110,000,000 ns (72.73 MiB/s) | 129,000,000 ns (62.02 MiB/s) | **1.17x** |

Both runs produced identical guest FNV-1a values
(`read=f6b74fa3fd9d0383`, `write=b956f2847c1d0383`) and the same host
`ffs2-read` SHA-256
(`72c14d9bb84a2c5257f17774116d174e7c6a97749bf21dacff4ea204510602cb`); every
image passed `fsck.ffs2 --check` as clean.

Quiet-host rerun (load average ~0.7-1.5, four rounds per mode, same image and
probe, DMA booted first in each round):

| Tree | Read DMA | Read PIO | Read ratio | Write DMA | Write PIO | Write ratio |
|---|---:|---:|---:|---:|---:|---:|
| `ata-dma` source `8cf5e07f` | 215.5 ms | 215.5 ms | **1.00x** | 73.5 ms | 71.0 ms | **0.97x** |
| merged `ata-dma-merge2` | 224.5 ms | 236.0 ms | **1.05x** | 71.5 ms | 82.0 ms | **1.15x** |

The merged run's DMA writes were stable at 70-72 ms across all four rounds,
while PIO writes varied 75-113 ms; that stability is the useful observation,
not a hardware throughput claim.  Both reruns produced the identical FNV/SHA
values and passed `fsck.ffs2 --check`.

Honest conclusion: there is **no reproducible read speedup** (1.00x-1.05x) and
the write ratio ranges from 0.97x to 1.15x once per-write flushes are removed.
The earlier 1.17x-1.84x write numbers were a loaded-host measurement and do not
withstand a quiet rerun.  The filesystem/VFS path and QEMU's per-command
bus-master overhead dominate this 8 MiB workload.  Do not claim an ATA DMA
speedup from this evidence; the architectural case for bus-master DMA on real
hardware (fewer port-I/O exits, lower CPU cost) remains unmeasured here.

A separate historical 64 MiB DMA-only run (the PIO round was stopped under
host load) gave
2,142,000,000 ns read (29.88 MiB/s) and 829,000,000 ns write (77.20 MiB/s),
read FNV `39270f4cc39d0383`, post-write SHA-256
`86651ad7298ffccc43b1ffc7ac726812ae82bae57f05f26785a238286117d269`, fsck clean.
Do not quote these as a 64 MiB comparison; only the DMA side ran.

Command used for both 8 MiB runs (the committed test now has the LBA48/fallback
phases opt-in and accepts a no-speedup read):

```sh
PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
QEMU_SLOT_DIR=/tmp/ferrum-qemu-slots-atadma \
    python3 tests/fs/ata_dma_test.py --rounds 1 --file-mb 8 \
        --pio-kernel build/ata-dma-kernel-pio.bin
```

The PIO-only kernel is built once into `build/ata-dma-pio-target` and cached;
`--pio-kernel` reuses it.  `--lba48` adds the 128 GiB high-offset phase and
`--fallback` builds/boots the `FERRUM_ATA_DMA_FAIL_ONCE=1` variant; the
fallback variant passed on the merged tree.

LBA48 high-offset run on the merged tree (`--lba48`, 8 MiB file, FFS2 at LBA
268435456 on a 128 GiB sparse disk): read 278 ms, write 78 ms, read FNV
`f6b74fa3fd9d0383`, write FNV `b956f2847c1d0383`, post-write SHA-256
`72c14d9bb84a2c52...`, `fsck.ffs2 --check` clean.  The first attempt failed
only because the driver had one shared `dma_first_lba48` flag (the read
consumed it, so the write marker was absent); the flag is now per direction.

## Other gates

The default kernel is exercised by `make test-fs`, `make test-ffs2` and
`make test-largefile`, all of which boot `-M pc` with `if=ide` disks and mount
FFS2/FAT32 through the ATA driver.  On the merged tree (2026-11-24)
`test-fs` returned 0, `test-ffs2` passed the read-only 7/7, RW/crash 17/17,
xattr/ACL 9/9 and snapshot 53/53 groups, and the 300 MiB `test-largefile`
write/read/fsync plus snapshot COW, reboot persistence and delete passed with
`fsck.ffs2` clean at every host check.  `make test-bios` passed 36/36 on the
same tree.  `make test-bios`/`make test-uefi` use q35, where the disk is
attached to AHCI; those gates cover boot integrity, not this driver.

## Non-claims

* No physical-hardware validation, no UDMA/multiword mode negotiation, no
  cable detection, no 80-wire handling.
* No IRQ-driven completion, MSI, NCQ, command queueing, hotplug, port
  multipliers, ATAPI, or secondary-channel-specific tuning.
* No AHCI/SATA parity; `kernel/src/ahci.rs` is a separate driver with its own
  PRDT/command-list path.
* No 4Kn ATA: a 4096-byte-logical-sector device must use AHCI/NVMe/USB paths.
* LBA48 is implemented (task-file high-order bytes and `READ/WRITE DMA EXT`);
  the high-offset phase that exercises it is opt-in and was **not** run in the
  final measured session, so LBA48 is code-complete but not machine-tested
  here.  The public sector API remains `u32`, so a single ATA disk is capped
  at 2^32-1 sectors (2 TiB) even though the task file supports 48-bit LBAs.
