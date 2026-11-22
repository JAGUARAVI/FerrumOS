# IOAPIC and PCI MSI/MSI-X (M1)

Status: **implemented and tested under QEMU TCG**.  This milestone adds real
interrupt delivery above the legacy 8259 PIC: ISA IRQ1/4/12 are routed through
the IOAPIC to the BSP LAPIC, and the NVMe driver uses one MSI-X (or MSI)
completion vector with the old polled loop retained as the bounded fallback.
There is no physical-machine validation on this host and no x2APIC, IOMMU
interrupt remapping, steering, multi-vector queue or AP-owned interrupt.

Evidence: `make test-irq` (BIOS + UEFI), `tests/irq/irq_test.py`, and the
serial transcript in `build/irq-test.log`.

---

## 1. MADT discovery

`kernel/src/acpi.rs` already parsed LAPIC, x2APIC, IOAPIC and LAPIC-override
entries.  M1 adds interrupt-source overrides (MADT type 2) and exposes the
IOAPIC ID/GSI basis:

| MADT type | Recorded |
|-----------|----------|
| 0  Processor Local APIC | APIC ID, enabled |
| 9  Local x2APIC | 32-bit APIC ID, enabled, x2 marker |
| 1  IOAPIC | ID, MMIO address, GSI base |
| 2  Interrupt Source Override | bus, source IRQ, GSI, polarity/trigger flags |
| 5  LAPIC address override | 64-bit LAPIC base |

At boot `acpi::print_topology()` prints every entry.  QEMU q35 reports one
IOAPIC (`id 0`, `0xfec00000`, GSI base 0), an ISA IRQ0 -> GSI2 override and
level/active-low overrides for the PCI link IRQs 5/9/10/11.  Overrides for
IRQ1/4/12 are absent in QEMU, so the ISA defaults apply.

## 2. IOAPIC validation and masking

`kernel/src/ioapic.rs`:

* Probes every MADT IOAPIC that passes validation:
  * 4 KiB aligned, `base + 0x1000 <= vmm::PHYS_MAX`;
  * does not intersect a `MEM_USABLE` range (added to `pmm` as
    `overlaps_usable`), so a bogus MADT pointer at RAM is rejected.
  * Addresses are used 1:1 through the kernel identity map (no new PTE).
* Reads `IOAPICVER`/`IOAPICID`, derives `entries = VER[23:16] + 1` (1..=240),
  and rejects a non-responding device (all-ones version).
* Masks **all** redirection entries before any route is enabled.
* Serialises selector/window pairs with an `IrqSpinLock`; a redirection entry
  is written masked first, then the high dword, then the final low dword.

If discovery, validation or the APIC check fails, the old PIC/PIT path is
retained and `irq` reports `ioapic: none`.

## 3. Legacy routes and EOI

The BSP LAPIC is enabled (`force_xapic`, `init_local`, LINT0 = ExtINT) before
routing.  The PIT stays on ISA IRQ0 through the 8259 into LINT0/ExtINT, so
`pit::on_irq`, scheduler ticks and the existing poll helpers are unchanged.
ATA is PIO-polled and never enables IRQ14/15, so no ATA route exists.

| ISA IRQ | Device | GSI (QEMU) | Vector | Default trigger |
|---------|--------|------------|--------|-----------------|
| 1  | PS/2 keyboard | 1  | 0x21 | edge, active-high |
| 4  | COM1 (when `serial_input::present()`) | 4 | 0x24 | edge, active-high |
| 12 | PS/2 mouse | 12 | 0x2c | edge, active-high |

An override changes GSI/polarity/trigger per entry.  Each route masks the
corresponding 8259 line before the IOAPIC entry is unmasked, so a byte can
only be consumed once.  `irq poll` masks the IOAPIC entries, unmasks the PIC
lines and sets the vector source back to `pic`; `irq legacy` reverses it.

EOI is issued exactly once:

* PIC-sourced legacy vector: `pic::eoi(irq)` then the device handler.
* IOAPIC-sourced legacy vector: device handler, then `apic::eoi()`.
* MSI/MSI-X vector: handler, then `apic::eoi()`.

`lapic.isr` is printed by `irq`; `0x00000000` after commands proves the
in-service bit was cleared.  `irq test` sends a self-IPI to reserved vector
`0x7e`, waits for delivery and reports the count/EOI/ISR.

## 4. PCI MSI/MSI-X

`kernel/src/msi.rs` walks the capability list safely: status bit 4 must be
set, pointers are dword aligned and inside `0x40..0xff`, the chain is limited
to 48 entries and a seen-bitmap terminates cycles.  Both MSI (type 0x05) and
MSI-X (type 0x11) capabilities are decoded.

MSI-X table validation requires the table and PBA to be in the caller's
memory BAR, `table_offset + n*16` and `pba_offset + ceil(n/64)*8` inside the
BAR size; the NVMe driver separately rejects a physical BAR extent at or above
the PCI 2^52 cap before mapping it.  QEMU's NVMe puts the table at BAR0 offset
`0x2000`, PBA at `0x3000`, both inside a 16 KiB BAR.

Programming order:

1. function mask set, enable cleared;
2. entry 0 masked, message address `0xfee00000 | (BSP_APIC_ID << 12)`, data =
   allocated vector, entry unmasked;
3. function mask cleared, MSI-X enable set;
4. PCI command Interrupt Disable cleared; NVMe `INTMS` written to 0.

MSI fallback programs the 32/64-bit message address and one vector with
`MME=0`.  `nvme irq off` sets the function mask and clears enable, writes
NVMe `INTMS = 0xffffffff`, and keeps the vector allocation and counters for
diagnostics.  `nvme irq on` reprograms the table and re-enables the function.

Vectors `0x60..0x7f` have dedicated IDT stubs (32 stubs in `msi.rs`) sharing
the `TrapFrame` ABI with `isr.s`.  `0x7e` is reserved for `irq test`; the
allocator hands out `0x60..0x7d`.  `alloc_vector` is a single lock-protected
first-fit over that range.  A stray/unclaimed MSI vector is counted and EOIed,
not a kernel panic.

## 5. NVMe completion path

`kernel/src/nvme.rs` uses one admin and one I/O queue, as before.  After the
controller is ready and before `Identify`, it tries MSI-X, then MSI, then
leaves `INTMS` fully masked.  `CREATE CQ` sets `IEN` only when a vector is
live.  `submit` keeps the same phase-tag completion polling and timeout, but
when a vector is live and `IF=1` it executes `hlt`; the handler only increments
an atomic counter and returns, and the EOI path runs in `idt.rs`.  A lost
interrupt still wakes on the 1 kHz PIT/APIC timer and the next poll consumes
the CQE, so the old bounded poll remains the fallback.

`nvme info` reports MSI/MSI-X vs polled, irq/polled completions, storm count,
`hlt`/`poll-spin` waits and hardware IRQs.  A single command that observes
more than 8 interrupts masks the function (`interrupt storm guard`).  The
NVMe driver's lock is a plain `SpinLock` (not IRQ-disabling) so the wait can
sleep; the handler never takes it.  The admin commands issued during boot can
complete synchronously before the first interrupt is delivered and are counted
as polled; QEMU I/O completions are asynchronous and take the `hlt` path.

## 6. Diagnostics

```
irq                       mode, IOAPIC mask/route table, LAPIC ISR/IRR/EOI,
                          legacy and MSI vector counters
irq vectors               same tables, plus unexpected nonzero vectors
irq reset                 zero vector/EOI and NVMe completion counters
irq legacy                IOAPIC delivery for IRQ1/4/12 (default)
irq poll                  mask those entries, restore PIC delivery
irq test                  self-IPI to 0x7e; prints count/delta/EOI/ISR/IF
nvme info                 MSI kind/vector, completion and wait counters
nvme irq off|on|status    mask/reprogram the NVMe function
```

## 7. Tests

`tests/irq/irq_test.py` boots q35 with `-cpu max -smp 1`, an IDE boot image
and an NVMe scratch image, and checks:

1. MADT IOAPIC/override lines and the three ISA routes.
2. `irq test` self-IPI delivery, `IF=1`, and `isr=0`.
3. `nvme selftest`/read/write completions advance the MSI-X counter; EOI
   count is at least the MSI count; no timeouts; storm counter 0.
4. `sendkey shift` advances IOAPIC vector 0x21 (IRQ1) without changing the
   shell line; the IRQ12 route is reported.
5. `nvme irq off` gives `0 irq / >=1 polled` and MSI count stays 0;
   `nvme irq on` restores interrupt-driven completions.
6. `irq poll` reports `src=pic (ioapic masked)` and serial input still works;
   `irq legacy` restores `src=ioapic`.
7. A no-NVMe boot reports no vector allocation, still routes the IOAPIC and
   passes `irq test`, with no panic.

Exact QEMU command line (BIOS, NVMe present):

```
qemu-system-x86_64 -M q35 -cpu max -m 1024 -smp 1 -display none -no-reboot \
  -vga std -serial unix:.../serial.sock,server=on,wait=on \
  -monitor unix:.../monitor.sock,server=on,wait=off \
  -drive file=build/ferrum-bios.img,format=raw,if=ide \
  -drive file=.../nvme.img,format=raw,if=none,id=nvme0 \
  -device nvme,drive=nvme0,serial=FERRUM01
```

The UEFI variant adds the two OVMF pflash drives and uses
`build/ferrum-uefi.img`.  The no-device boot omits the last two NVMe arguments.

## 8. Limits (M1)

* xHCI and AHCI remain polled (from the PIT) and do not use MSI/MSI-X; the
  capability parser is generic but only NVMe was converted in this milestone.
* No x2APIC destination mode; a BSP APIC ID above 255 leaves the PIC in charge.
* No IOMMU interrupt remapping (VT-d/AMD-Vi), so MSI is not safe behind an
  active remapping unit.  Firmware must leave the IOMMU off/transparent.
* No MSI steering/affinity: every destination is the BSP LAPIC, and APs own
  no interrupts.
* One NVMe admin and one I/O queue; no multi-vector per-queue interrupts,
  coalescing, or per-CPU completion queues.
* No level-triggered PCI link routing beyond what an ISA source override
  specifies; the PIT remains on the PIC/ExtINT path, not the IOAPIC.
* No MSI-X table remapping if `BIR != 0`; such a device falls back to MSI or
  polling rather than touching an unmapped BAR.
* The IOAPIC is taken over after ACPI parsing; firmware that leaves a legacy
  vector unmasked on an IOAPIC before that point is outside the supported
  handoff (the LAPIC is not enabled until `ioapic::init`).  QEMU hands off
  with all redirection entries masked.
* The IOAPIC (and LAPIC) pages are accessed through the 1:1 identity map and
  therefore rely on firmware MTRRs marking `0xfec00000`/`0xfee00000` uncached,
  as the existing xAPIC and NVMe identity paths already do.  There is no
  explicit PCD remap for the low 8 GiB identity map.
* No physical-machine validation on this host.  QEMU 8.2.2 TCG is the test
  bench; real hardware still needs MADT/IOAPIC quirks, x2APIC and IOMMU
  verification.

## 9. Related fixes found while validating this milestone

* `console::_print` used to restore the caller's flags before the console
  lock guard dropped; the guard then restored the flags captured inside the
  critical section (IF=0).  Every print therefore left interrupts disabled in
  the caller, and a shell `nvme` command was always a polled context.  The
  guard is now scoped and the caller's flags are restored afterwards; `irq
  test` prints `entry if=1` as a regression check.
* The user-fault path took `IRQ_LOCK` and then called `kill_current`, which
  schedules away and never returns.  The guard was left held forever, so the
  second user fault on that CPU deadlocked.  `kill_current` already takes the
  scheduler lock and the trap gate has cleared IF, so the extra IRQ lock was
  removed; `make test-security` K-02 (two faults, two prompts) now passes.
  This bug was present on the unmodified base and is not caused by the IOAPIC
  or MSI work.
