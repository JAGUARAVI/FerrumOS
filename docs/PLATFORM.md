# Platform: PCIe, IOMMU, ACPI objects and firmware display handoff

This document covers the platform layer a real x86_64 machine needs before a
GPU (or any DMA-capable device) driver can work: PCI Express configuration
space, MSI/MSI-X at scale, the IOMMU translation domain and its fault path,
ACPI platform objects, and the VBE/GOP framebuffer handoff to KMS.

Status: PCIe **Implemented, Bounded**; IOMMU **Implemented, Bounded**;
ACPI objects **Partial**; display handoff **Implemented, Bounded**.
The test machine is QEMU 8.2.2 with TCG and no `/dev/kvm`; no
physical-machine validation is claimed.

Evidence: `kernel/src/pcie.rs`, `kernel/src/iommu.rs`, `kernel/src/msix.rs`,
`kernel/src/acpi_platform.rs`, `kernel/src/display.rs`,
`kernel/src/platform_cmd.rs`, `kernel/src/sysfs.rs`,
`tests/platform/platform_test.py`, `make test-platform`,
`tests/linux/procsys_gate.c` (`PROCSYS-PLATFORM-OK`).

## PCIe / MMCONFIG (ECAM)

`pcie.rs` parses the ACPI MCFG table and maps each allocation window
uncached at PML4 slot 395 (`0xFFFF_C600_0000_0000`), copied into every Linux
PML4 like the other driver windows.

* **MCFG layout**: ACPI 6.x is a 36-byte header followed by **8 reserved
  bytes**, so allocation entries start at offset 44.  Parsing at 36 reads
  the reserved bytes as an address and bus range.
* **ECAM addressing**: 4 KiB per function, 8 functions per device (32 KiB),
  32 devices per bus (1 MiB).  A device stride of 32 x 4 KiB skips three
  devices per step and reads all-ones from unmapped space.
* Each window is rejected unless it is 1 MiB aligned, its bus range is
  forward, its extent is inside the identity map and it does not overlap
  ACPI-usable RAM.
* Config reads/writes route to ECAM when the bus is covered and to
  CF8/CFC otherwise; a per-access counter records which mechanism served the
  access.  Extended config space (0x100..0xFFF) is only readable through
  ECAM.
* **Self-check**: for every bus-0 function, seven standard header dwords read
  through ECAM must equal the same dwords read through CF8.  The boot report
  prints `boot.pci.ecam_cf8 checked=N mismatched=0`; `mismatched != 0` is a
  hard failure of the mapping.

### Capability walking

* Standard capability list: PCIe (type, link speed/width, slot capability and
  physical slot number), MSI/MSI-X offsets, power management.
* Extended capability list (ECAM only): AER, VC, DSN, ACS, ARI, ATS, SR-IOV,
  PASID, LTR, TPH, DPC, PTM.  The list is hashed so the boot report can
  compare two config images without trusting individual fields.
* Bridge windows: I/O, 32-bit memory, and the 64-bit prefetchable pair; the
  secondary bus is used to descend into the hierarchy, so a device behind a
  root port is enumerated on its own bus.
* SR-IOV: VF count, enabled count, VF device id, first-VF routing id and VF
  BAR sizes.  VF BAR sizing is only done when VF Enable is clear and the PF
  is not decoding memory, so a live PF is never disturbed.

Limits: no PCI resource *assignment* (windows come from firmware); no
secondary-bus renumbering; no ARI enumeration beyond what the VF RID
reports; no hotplug *interrupt* (the hotplug state is reported and polled).

## Interrupts at scale

`msi.rs` owns capability discovery and one-vector programming for NVMe and
e1000e.  `msix.rs` adds the platform pieces:

* program an arbitrary MSI-X table entry with an explicit destination APIC
  id;
* move a live vector between CPUs by masking, rewriting address/data and
  unmasking;
* a storm self-test: QEMU's `edu` device raises N interrupts and the guest
  requires delivered == injected (paced: 64/64; burst: 256/256, 0 lost);
* per-CPU delivery columns from `irq::cpu_count`.

The IOAPIC still routes ISA IRQ1/4/12 to the BSP, and the MSI destination is
the 8-bit xAPIC field.  x2APIC destinations above 255 are out of scope; a
machine with such an APIC id falls back to the PIC for legacy lines.

## IOMMU: VT-d and AMD-Vi

`iommu.rs` discovers VT-d from DMAR (DRHD, RMRR, ATSR, SATC) and AMD-Vi from
IVRS (IVHD, IVMD), validates every register base against the identity map
and usable RAM, and reads CAP/ECAP.

### VT-d programming (the parts that are easy to get wrong)

* **RTADDR before SRTP.**  Setting SRTP while RTADDR is still zero makes the
  hardware read the root table from physical 0 -- the real-mode IVT -- and
  every "root entry" is garbage.  QEMU reports
  `invalid root entry hi=0xf000ff53...` for exactly this ordering bug.
* **Legacy context entry layout.**  The low 64-bit word holds P, FPD, TT and
  the SLPT pointer; AW and the 16-bit domain id live in the **high** word.
  Putting the domain id in the low word overlaps the page-table pointer and
  the hardware walks random memory.
* **AW=1 means a 3-level table starting at the PDPT**, not a 4-level PML4.
  The first bench run built PML4-shaped tables for a 39-bit AGAW and every
  translation failed.
* **Fault records start at 0x220**, and the record's present/fault bit is bit
  63 of the high word.  `PPF` in FSTS is not a reliable gate: a compressed
  fault can be recorded without it.
* **IOTLB invalidation is the register at 0xF8** (`IVT` bit 63, global flush
  bit 60), not the context-cache command at 0x28.  Writing the IOTLB bits to
  CCMD does nothing.

### Domains

* **Identity domain**: IOVA == PA for the first 4 GiB with 2 MiB leaves.
  Every enumerated PCI function gets one at boot, *before* translation is
  enabled, so an existing driver's DMA is not blocked by a unit that was
  turned on too early (observed as `AHCI: bad command list buffer address`).
* **Translation domain**: an empty 3-level table; the owner maps individual
  4 KiB pages.  A DMA to an unmapped IOVA faults and the device cannot write
  memory.  This is what lets a GPU be given only its own pages.
* **Fault handling**: the fault-event interrupt is masked and faults are
  polled; `first_fault` returns source id, reason, address and read/write,
  and `clear_faults` W1Cs the records.

### The isolation gate

`iommu selftest` creates a translation domain for QEMU's `edu` DMA engine,
maps a source and destination page, proves an in-domain DMA copies bytes,
revokes the destination leaf, invalidates the IOTLB, issues the same DMA
again and requires:

* the destination page is byte-for-byte unchanged (`page_untouched=1`);
* the unit recorded a fault with edu's source id and the revoked IOVA.

Measured on the bench: `stage=dma_in_domain ok=1`, `stage=revoke ok=1`,
`stage=isolation ok=1 page_untouched=1`,
`stage=fault sid=0400 reason=5 addr=0xc000000 write ok`.

Note on `edu`: its direction enum is named from the device's side
(`FROM_PCI` reads host memory into the device buffer, `TO_PCI` writes the
buffer to host memory), and its default `dma_mask` is 28 bits, so scratch
pages must live below 256 MiB.

Limits: no interrupt remapping (MSI stays in compatibility format; the report
shows the ECAP IR/EIM capability and whether firmware left an IRT enabled);
no nested/second-level translation; no PASID/ATS enablement; no queued
invalidation; AMD-Vi is discovered and reported but its command ring is not
programmed, so the state stays `unusable` rather than claiming protection.

## ACPI platform objects

`acpi_platform.rs` reads the FADT (which names the DSDT at offset 0x28, or
the 64-bit `X_DSDT` at 0x8C) and walks the AML with a bounded decoder.

* `_S3_`/`_S4_` packages give the sleep types; `boot.acpi sleep` reports them.
  Entering a sleep state is **not** implemented.
* `_PRT` is parsed when it is a spec-shaped `Name` package; QEMU q35 instead
  declares `_PRT` as a method returning `PRTP`/`PRTA`, and its address
  encoding is non-standard.  The report says `prt entries=0` and
  `present_prt=1` rather than inventing routes.
* Thermal zones: a literal `_TMP` is reported as a temperature; a method-only
  `_TMP` is reported as `dynamic` and not sampled.  No EC access.
* Batteries: a literal `_BIF` fills `BAT0`; a machine with no battery or
  thermal zone shows `batteries=0 thermal=0`.
* Every SSDT is scanned as well as the DSDT, and each table is walked from
  the end of its 36-byte header.  The AML decoder is bounded and was
  corrected against a real firmware-injected table
  (`tests/platform/thermal_battery.aml`, loaded with QEMU `-acpitable`):
  `Scope` and named ExtOps are opcode+PkgLength+NameString (the length comes
  *before* the name), and a `Package` length can overrun one byte into the
  next object's opcode, so the walker steps back when the consumed byte is a
  definition opcode.  Measured on that table: `boot.acpi.thermal name=TZ01
  kind=fixed temp_c=57` and `boot.acpi.battery name=BAT0 unit=mw design=52000
  last_full=48000 mv=11000 present=1` -- a real parse, not a mock.
* Power resources: `PowerResource(NAME, level, order)` declarations are
  recorded; `_DSM`/`_OSC`/`_EJ0` presence is reported as presence, never as
  execution.
* PCIe hotplug slots come from the Slot Capabilities physical slot number.

## Firmware display handoff

The BIOS loader asks VBE for a 32-bpp linear framebuffer; the UEFI loader
reads the GOP mode.  Both are **live** scanouts: the panel is already showing
that memory.  The kernel keeps painting the exact buffer the loader reported
and never re-initialises the display destructively.

* `boot.display` reports provenance (vbe/gop), address, geometry and
  `console_same=1` when the console is painting the same buffer.
* `boot.display.kms first_frame=console` records that the first KMS frame is
  the live console surface, not a black modeset.
* `test-platform` takes a QMP `screendump` at the first shell prompt and
  requires a painted fraction >= 0.5%; measured 6.2% (BIOS) and 5.2% (UEFI)
  on the bench.  A kernel that reset the display would be black there.
* EDID: a firmware-provided blob in `BootInfo.reserved[0..1]` is validated
  (header, checksum, extension blocks, first detailed timing).  No DDC probe
  is performed: touching a real machine's I2C pins before the GPU driver owns
  them is unsafe.  Machines that provide no blob report `edid.none`.

## User-visible surface

`/sys/kernel/platform/` is generated from live state:

```
iommu/state     absent | unusable | identity | translating
iommu/units     count + per-unit kind/base/cap/ecap
iommu/domains   count + per-domain did/identity/mapped
pcie/ecam       windows/bytes/mcfg/ready + per-window bus range
pcie/devices    count + vendor:device@bus:dev.fn + PCIe type
acpi/sleep      s1/s3/s4 + SLP_TYP values
acpi/objects    prt/thermal/batteries/hotplug/power_resources counts
display         provenance/address/geometry/console_same/kms_first_frame
display/edid    present/source/bytes/manufacturer/product/timing
```

Boot report lines: `boot.pci.*`, `boot.iommu.*`, `boot.acpi.*`,
`boot.display.*` and the `IOMMU-REPORT-BEGIN`/`END` markers.

## Test gates

| Target | What it proves |
|---|---|
| `make test-platform` | PCIe/ECAM vs CF8 agreement, extended caps, root-port/bridge decode, SR-IOV walk, MSI storm 64/64 and burst 256/256, per-vector affinity to an AP, VT-d translation domain with a real DMA isolation fault, identity fallback, and a painted framebuffer at first prompt; BIOS and UEFI, with and without `intel-iommu`. |
| `make test-irq` | IOAPIC routing, NVMe MSI-X, self-IPI, poll/legacy modes. |
| `make test-smp` | AP bring-up and per-CPU timers used by the affinity test. |
| `tests/linux/procsys_gate.py` | `/sys/kernel/platform` values through the Linux ABI (`PROCSYS-PLATFORM-OK`). |

## Non-claims and the next physical-machine step

* No physical-hardware validation.  QEMU TCG is the only bench.
* No interrupt remapping, PASID, ATS, nested translation, AMD-Vi enablement,
  resource assignment, device hotplug interrupt, sleep-state entry or DDC
  EDID probe.
* Smallest next step on real hardware: boot the BIOS image with a serial
  cable, capture `boot.pci.ecam*`/`boot.iommu*`, and confirm the MCFG window
  and DMAR unit the firmware reports.  If `boot.iommu state=identity` appears,
  the VT-d root table and identity domains are live on that machine; the
  translation self-test needs an equivalent to `edu` (any device with a
  documented DMA engine) or the first GPU driver's ring buffer.
