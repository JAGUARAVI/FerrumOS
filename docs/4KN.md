# 4Kn (4096-byte logical sector) storage

FerrumOS addresses block devices in their **logical sectors**.  The block
layer accepts 512-byte and 4096-byte logical sectors; every partition LBA,
FAT BPB sector and FFS2 block is interpreted in those units.  A device that
reports 4096-byte logical sectors is never presented to a filesystem as if it
had 512-byte sectors.

## Detection and diagnostics

`blk` prints the logical geometry and labels it:

```
block devices:
  ahci0  1048576 sectors x 512 B (512e)
  nvme0  114688 sectors x 4096 B (4Kn)
volumes:
  nvme0:1  start=256 sectors=81920 type=0xef
  nvme0:2  start=82176 sectors=16384 type=0x99
```

AHCI takes the logical sector size from IDENTIFY words 117/118 (when word 106
advertises them); NVMe takes it from the active LBA format's `LBADS`.  The
legacy ATA transport (both PIO and the bus-master DMA path in
[ATA_DMA.md](ATA_DMA.md)) and USB BOT remain 512-byte-only.  A 4096-byte-LBA
device attached to legacy IDE is not registered by the block layer; use
AHCI/NVMe for 4Kn media.

## Partitions

MBR and GPT parsing use the device logical sector size:

* MBR entries are still at byte 446..510 of LBA 0, but `start_lba` and
  `sector_count` are logical sectors.
* GPT headers are read at LBA 1 / last LBA with the header CRC over
  `header_size <= logical_sector_size`; `my_lba` must match the LBA read.
* The entry array is CRC'd as the exact `entry_count * entry_size` byte
  stream and is read in logical-sector units.  An entry size that does not
  divide the logical sector is rejected.
* A torn primary header/table falls back to the backup header and backup
  table at the end of the device.  A device with a protective MBR but no
  valid GPT exposes no whole-disk fallback volume.

## Filesystems

| Filesystem | 512e | 4Kn | Notes |
|---|---|---|---|
| FAT32 | yes | yes | BPB `bytes_per_sector` must equal the device logical sector size. 4Kn images use `mkfs.vfat -S 4096`. |
| FerrumFS2 (FFS2) | yes (8 sectors/4 KiB block) | yes (1 sector/4 KiB block) | format block remains 4096 bytes. |
| FerrumFS1 | yes | **refused** | on-disk format stores block numbers as eight 512-byte sectors and has no logical-sector-size field. Mounting on 4Kn would address the wrong bytes. |
| ext2 | probe only | probe only | no live mount driver. |
| USB BOT | yes | refused | SCSI BOT path is 512-byte only; a 4Kn USB device is reported and not registered. |

A 512-byte-BPB FAT32 image on a 4Kn partition is rejected before any FAT
metadata is trusted:

```
fat32: BPB sector size 512 does not match device logical sector size 4096; refusing
mount: /mnt/bad: Unsupported
```

## Test

`make test-4kn` runs `tests/fs/4kn_test.py` with QEMU q35 and:

```
-drive file=build/ferrum-bios.img,format=raw,if=ide,index=0
-drive file=gpt4k.img,format=raw,if=none,id=nvme4k
-device nvme,drive=nvme4k,serial=FERRUM4K,logical_block_size=4096,physical_block_size=4096
```

It builds a real 4Kn GPT with a 4K-BPB FAT32 partition and a 4K-block FFS2
partition, mounts both read-write, reads/writes files, shuts down, and checks
the host images with `fsck.vfat`, `mdir`, `mtype`, `fsck.ffs2` and
`ffs2-read`.  A second boot checks a 4Kn MBR and rejects a 512-byte FAT on
the same 4Kn device.  A third boot tears the primary GPT header CRC and
recovers both partitions from the backup.

## Known gap: QEMU 8.2 AHCI 4Kn

The AHCI driver already derives its sector size from IDENTIFY and uses it for
DMA lengths.  QEMU 8.2.2, however, cannot instantiate a 4096-byte-LBA
`ide-hd`:

```
$ qemu-system-x86_64 ... -device ide-hd,drive=ahci4k,bus=ide.1,logical_block_size=4096,physical_block_size=4096
qemu-system-x86_64: ... discard_granularity must be 512 for ide
```

Without `discard_granularity`, QEMU rejects
`logical_block_size > physical_block_size`; setting it to 4096 is then
rejected because IDE requires 512.  The test probes this and records the
exact error instead of claiming an AHCI 4Kn boot.  NVMe 4Kn exercises the
same block/filesystem paths end to end.  On hardware (or a QEMU that accepts
it) an AHCI disk reporting 4096-byte logical sectors is handled by
`ahci::disk_at` -> `Device.sector_size` -> the same 4Kn paths.

## Remaining gaps

* USB BOT 4Kn remains rejected (SCSI layer is 512-byte-only).
* Legacy ATA 4Kn is not supported: PIO and DMA are 512-byte transports and the
  block layer never registers a non-512-byte ATA disk.
* FerrumFS1 4Kn is refused; migrating it needs a new on-disk field/version.
* No 4Kn optical/ATAPI, 4Kn partitioning tools in the guest, or 4Kn boot
  (the boot loaders and embedded images remain 512-byte).
* QEMU 8.2 cannot create an AHCI 4Kn disk, so AHCI 4Kn is code-complete but
  not machine-tested on this host.
