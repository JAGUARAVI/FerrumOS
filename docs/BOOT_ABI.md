# FerrumOS Boot ABI v1

FerrumOS boots from two independent loaders:

| Path | Entry | Purpose |
|------|-------|---------|
| BIOS | MBR (LBA 0) → stage2 (LBA 1) | legacy PCs / QEMU `-M pc` |
| UEFI | `\EFI\BOOT\BOOTX64.EFI` on the ESP | modern machines (including the target laptop) |

Both loaders MUST place the kernel flat binary at physical `0x100000` and reserve
`0x100000 .. 0x900000` (8 MiB) for the kernel image, BSS and boot stack.

They then enter 64-bit long mode with identity paging of at least the first
4 GiB and jump to virtual/physical `0x100000` with:

* `RDI` = physical address of `BootInfo`
* `RSP` = any valid writable stack below 4 GiB (kernel entry replaces it)
* interrupts disabled, direction flag clear
* `CS` = flat 64-bit code descriptor, `DS/ES/SS` = flat data descriptor

The kernel entry zeroes its own `.bss` and installs its own page tables. Loaders
do not need to map the framebuffer above 4 GiB or any memory above 4 GiB.

Magic (u64): `0x534F4D5552524546` = ASCII `FERRUMOS` little-endian.

## BootInfo (128 bytes, `repr(C)`)

| off | type | field | notes |
|----:|------|-------|-------|
| 0 | u64 | magic | must be `0x534F4D5552524546` |
| 8 | u32 | boot_type | 1 = BIOS, 2 = UEFI |
| 12 | u32 | version | 1 |
| 16 | u64 | kernel_phys | 0x100000 |
| 24 | u64 | kernel_size | reserved bytes, 0x800000 |
| 32 | u64 | memmap_ptr | physical pointer to `MemMapEntry[]` |
| 40 | u32 | memmap_count | number of entries |
| 44 | u32 | memmap_stride | 24 |
| 48 | u64 | fb_addr | physical framebuffer, 0 if none |
| 56 | u32 | fb_width | pixels |
| 60 | u32 | fb_height | pixels |
| 64 | u32 | fb_pitch | bytes per scanline |
| 68 | u32 | fb_bpp | bits per pixel (32 for linear modes) |
| 72 | u32 | fb_red_mask | numeric channel mask in the 32-bit pixel |
| 76 | u32 | fb_green_mask | e.g. 0x0000FF00 |
| 80 | u32 | fb_blue_mask | e.g. 0x000000FF |
| 84 | u32 | fb_present | 1 = linear framebuffer valid, 0 = VGA text 0xB8000 |
| 88 | u64 | rsdp | physical ACPI RSDP, 0 if unknown |
| 96 | u64 | tsc_hz | 0 (kernel calibrates) |
| 104 | u64[3] | reserved | zero |

## MemMapEntry (24 bytes)

| off | type | field |
|----:|------|-------|
| 0 | u64 | base |
| 8 | u64 | len |
| 16 | u32 | type |
| 20 | u32 | attr (UEFI attrs or 0) |

Types: `1` usable, `2` reserved, `3` ACPI reclaim, `4` ACPI NVS, `5` bad.
UEFI map conversion: `EfiConventionalMemory` → 1, `EfiACPIReclaimMemory` → 3,
`EfiACPIMemoryNVS` → 4, everything else → 2 (including boot services and loader
memory; the kernel does not reclaim firmware memory).

## BIOS disk layout

| LBA | content |
|-----|---------|
| 0 | stage1 MBR (partition table + 0x55AA) |
| 1..64 | stage2 (max 64 sectors, 32 KiB) |
| 128 | kernel flat binary (up to 8 MiB) |
| 2048.. | FAT32 EFI System Partition (type 0xEF) with `EFI/BOOT/BOOTX64.EFI` and `kernel.bin` |

Stage2 kernel header (patched into the stage2 binary at offset `0x1F00`):

```
u32 magic = 0x4E52454B ("KERN")
u32 kernel_lba
u32 kernel_sectors
u32 load_addr = 0x00100000
u32 reserved[4] = 0
```

Channel masks are numeric masks in the little-endian 32-bit pixel, not enum
names: BGRX memory (bytes B,G,R,X) has red=0x00FF0000, green=0x0000FF00,
blue=0x000000FF; RGBX memory has red=0x000000FF, green=0x0000FF00,
blue=0x00FF0000. The kernel and user desktop pack pixels from these masks.

## Memory the kernel reserves / reuses

* `0x00000..0x9FFFF` low memory (BIOS data, EBDA, VGA) — reserved
* `0x100000..0x900000` kernel — reserved
* bootinfo and memory map pages — reserved via the memory map or by the kernel
* framebuffer range — reserved
* all ACPI NVS/reclaim for now — reserved
