# FerrumOS UEFI loader

`boot/uefi/BOOTX64.EFI` is a freestanding 64-bit UEFI application. It loads
`\kernel.bin` from the same FAT ESP it was booted from, builds the
`docs/ARCHITECTURE.md` handoff state, leaves boot services, and jumps to the flat
kernel image at physical `0x1000000` (16 MiB, above the Linux low user window).

No external dependencies: plain C11 with the Microsoft x64 calling convention,
hand-written UEFI protocol structs, built by `clang` + `lld-link`.

## Build

```sh
tools/build_uefi.sh
```

Output: `boot/uefi/BOOTX64.EFI` (PE32+ EFI application, x86-64).

`file(1)` reports:

```
BOOTX64.EFI: PE32+ executable for EFI (application), x86-64, 5 sections
```

Requirements: `clang`, `lld-link`, `llvm-objcopy`. The script is
reproducible — it wipes and regenerates `boot/uefi/obj/` and the `.efi`.

## Test (QEMU + OVMF)

```sh
bash boot/uefi/test/test_uefi.sh            # stub kernel, magic check
bash boot/uefi/test/test_uefi.sh --probe    # self-checking ABI verifier
```

The script builds the stub (`tools/build_stub.sh`) or the probe
(`boot/uefi/test/build_probe.sh`), makes a 64 MiB FAT32 ESP with `mtools`,
copies `BOOTX64.EFI` to `/EFI/BOOT/` and the kernel to `/kernel.bin`, and boots:

```sh
qemu-system-x86_64 -M q35 -m 512 -vga std \
  -drive if=pflash,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd \
  -drive if=pflash,format=raw,file=build/OVMF_VARS.test.fd \
  -drive file=build/uefi-esp.img,format=raw,if=ide \
  -display none -serial file:build/uefi-serial.log -net none -no-reboot
```

Firmware needs about 5–10 s. `timeout` kills QEMU afterwards; a serial log
ending in `STUB-HALT` (stub) or `PROBE-HALT` (probe) is the expected result.

Serial log tail (stub):

```
FERRUM-UEFI: FerrumOS UEFI loader
FERRUM-UEFI: kernel.bin size 4155 bytes
FERRUM-UEFI: 64 MiB window busy, claiming free runs
FERRUM-UEFI: kernel span is all ours, loading in place
FERRUM-UEFI: loaded kernel at 0x0000000001000000
FERRUM-UEFI: GOP 1280x800 pitch 5120 fb 0x0000000080000000
FERRUM-UEFI: trampoline 49 bytes at 0x0000000000030000
FERRUM-UEFI: rsdp 0x000000001fe6b014
FERRUM-UEFI: bootinfo at 0x0000000000007000 magic 0x534f4d5552524546
FERRUM-UEFI: memory map 37 entries
STUB bootinfo=0x534f4d5552524546
STUB magic OK
STUB-HALT
```

### Probe kernel

`boot/uefi/test/probe.c` is a test-only kernel that verifies the ABI rather
than trusting it. It checks:

* `RDI == 0x7000`, magic, `boot_type`, `version`, `kernel_phys`, `kernel_size`,
  `memmap_ptr`, `memmap_stride`, `memmap_count`, `tsc_hz`, reserved words
* `CR3 == 0x40000`, `CR0.PG`, `PML4[0]`, `PDPT[0..3]`, all 4×512 PD entries
  (present + rw + PS + right physical base), `PML4[1]` unused
* identity translation of low RAM, handoff pages, the kernel window and the
  top of 4 GiB; `0x100000000` unmapped unless the GOP buffer lives there
* memory-map entries: page alignment, nonzero length, type in 1..5, usable RAM
  present, kernel window described but **not** advertised as usable
* framebuffer: bpp/pitch/masks plausible and disjoint, identity-mapped, plus a
  write/readback of the first and last scanline
* ACPI RSDP signature `"RSD PTR "` and both checksums
* `IF` and `DF` clear at entry

`--probe` requires `PROBE RESULT: PASS` in the serial log.

## File layout

| Path | Purpose |
|------|---------|
| `boot/uefi/loader.c` | the whole loader: file IO, allocations, paging, BootInfo, EBS |
| `boot/uefi/efi.h` | minimal UEFI types, protocols, and ABI offset static asserts |
| `boot/uefi/bootinfo.h` | `BootInfo` (128 B) and `MemMapEntry` (24 B) with size asserts |
| `boot/uefi/trampoline.S` | position-independent handoff stub (source) |
| `boot/uefi/trampoline_blob.S` | `.incbin`s `obj/trampoline.bin` into the image |
| `boot/uefi/uefi.ld` | linker script for the PE32+ image |
| `boot/uefi/obj/` | build intermediates (generated, not committed) |
| `boot/uefi/test/test_uefi.sh` | ESP creation + QEMU/OVMF boot + assertions |
| `boot/uefi/test/probe.c` | self-checking verification kernel |
| `boot/uefi/test/probe_entry.S`, `probe.ld`, `build_probe.sh` | probe build |
| `tools/build_uefi.sh` | reproducible build, prints the output path |

## Boot sequence

1. **Boot device.** `LoadedImage->DeviceHandle` → `EFI_SIMPLE_FILE_SYSTEM_PROTOCOL`
   → `OpenVolume` → `\kernel.bin` (note: loader's own path is ignored, so the
   kernel always comes from the ESP the image was loaded from).
2. **Kernel image.** Size from `EFI_FILE_INFO`, contents read into the window at
   `0x1000000`. Exactly 64 MiB (`0x4000000`) is reserved: image + BSS + boot
   stack.  The tail beyond the image is zeroed, but only in memory the loader
   owns.
3. **Fixed structures** (all `AllocateAddress` + `EfiLoaderData`, failure is
   fatal and loudly reported):

   | Phys | Size | Use |
   |------|------|-----|
   | `0x007000` | 4 KiB | `BootInfo`, zeroed |
   | `0x008000` | 4 KiB | up to 128 × 24-byte `MemMapEntry` |
   | `0x030000` | 4 KiB | trampoline blob |
   | `0x040000` | 32 KiB | page tables (`0x40000` PML4, `0x41000` PDPT, `0x42000..0x45000` PDs, `0x46000` spare PD) |
   | `0x08F000` | 8 KiB | best-effort trampoline stack (sp = `0x90000`) |

4. **Identity paging.** `PML4[0]` → `PDPT`; `PDPT[0..3]` → four PDs; each PD is
   512 present+writable, supervisor, `PS` 2 MiB pages covering `0..4 GiB`
   exactly. If the GOP buffer is at or above 4 GiB, the 1 GiB `PDPT` slot that
   contains it points at a spare PD mapping that 1 GiB window (skipped beyond
   512 GiB). NX is not enabled (EFER.NXE is firmware state; 2 MiB pages here are
   executable, which is fine for a handoff map).
5. **Framebuffer.** `LocateProtocol(GOP)`. Keeps the current mode when it is
   RGBX/BGRX, or BitMask with three distinct contiguous 8-bit channels, and has
   a nonzero linear buffer. Otherwise `SetMode` tries 1024×768, then 1280×800,
   then 800×600. Masks follow the pixel format; `fb_present=0` if GOP is absent
   or no acceptable mode exists.
6. **RSDP.** Scans `EFI_CONFIGURATION_TABLE` for ACPI 2.0
   (`8868E871-…`) and falls back to ACPI 1.0 (`EB9D2D30-…`).
7. **Memory map.** Descriptors converted to ABI types — `EfiConventionalMemory`
   → 1, `EfiACPIReclaimMemory` → 3, `EfiACPIMemoryNVS` → 4, everything else → 2 —
   coalescing adjacent same-type ranges. `EFI_MEMORY_DESCRIPTOR.DescriptorSize`
   is honoured (OVMF uses 48 bytes, not 40).
8. **ExitBootServices.** The map buffer is allocated exactly once *before* the
   handoff loop. EDK2 issues a fresh map key on every `GetMemoryMap`, and console
   output perturbs the map too, so the critical section

   ```
   GetMemoryMap -> convert -> ExitBootServices
   ```

   is silent and allocation-free. A stale key (`EFI_INVALID_PARAMETER`) retries
   the silent section up to 8 times. On success nothing calls firmware again;
   if a staged copy is pending it is copied up to `0x1000000`, then the
   trampoline runs.
9. **Trampoline** (position-independent blob at `0x30000`):

   ```
   cli; cld
   mov rdi, 0x7000
   mov rsp, 0x90000
   btr cr4, 7            ; drop PGE so the CR3 load flushes
   mov cr3, 0x40000
   jmp 0x1000000
   ```

   UEFI's own flat 64-bit GDT/CS/DS/SS are kept — no segment reloads. The blob
   is position independent (immediates and register moves only).

## Firmware quirks handled

* **Low memory is not free under OVMF/q35.** OVMF owns ACPI NVS/runtime pages
  in low memory (the old 8 MiB kernel window hit a hole at `0x800000`). A
  single 64 MiB `AllocateAddress` at `0x1000000` therefore may fail. The loader
  falls back to claiming every conventional run in the window; if the pages the
  image spans are all conventional it reads the image straight in, otherwise
  (firmware-owned pages inside the span) it stages the image in memory below
  4 GiB and copies it up after `ExitBootServices`, when firmware no longer owns
  those pages. The ABI's 64 MiB reserve at `0x1000000` is honoured either way.
* **Memory-map key churn.** Handled by the single-allocation, silent critical
  section described above; a naive retry loop spins forever because printing
  the retry message itself invalidates the key.
* **`DescriptorSize`.** Firmware may report 48-byte descriptors; every walk uses
  the reported size, never `sizeof`.
* **`-nodefaults` removes the VGA device**, so `LocateProtocol(GOP)` fails and
  the loader correctly reports `fb_present=0`. The test script passes
  `-vga std` and gets a 1280×800 RGBX linear framebuffer.

## Failure behaviour

Every fatal path prints `FERRUM-UEFI: FATAL: <reason> (status 0x…)` on ConOut and
halts with `cli; hlt` — it never returns to firmware. Covered cases include a
missing/unreadable `\kernel.bin`, an empty or >64 MiB kernel, unavailable fixed
allocations, no contiguous memory for the kernel, an oversized memory map, and
`ExitBootServices` never accepting a key.
