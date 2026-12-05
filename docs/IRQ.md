# Interrupts and interrupt routing

This document describes the kernel interrupt paths: the 8259 PIC baseline, the
xAPIC local APIC, MADT IOAPIC routing for legacy ISA lines, PCI MSI/MSI-X, and
the one interrupt-driven storage device (NVMe) with its polled fallback. It is
a kernel document; per-device queue behaviour is in [DRIVERS](DRIVERS.md).

Status: PIC/PIT **Implemented**; xAPIC local APIC and IPIs **Implemented**;
IOAPIC ISA routing **Implemented, Bounded**; PCI MSI/MSI-X **Implemented,
Bounded**; NVMe MSI-X with polling fallback **Implemented**. There is no
x2APIC destination mode, no IOMMU interrupt remapping, no interrupt steering
and no device interrupt delivered to an application processor.

The test bench is QEMU 8.2.2 with TCG and no `/dev/kvm`. No physical-machine
interrupt-controller validation is claimed.

## Vector map

| Range | Use |
|---|---|
| `0x00..0x1f` | CPU exceptions; `#NM` is the lazy-FPU path |
| `0x20..0x2f` | remapped ISA IRQs, `vector = 0x20 + irq` |
| `0x41` | local APIC timer |
| `0x60..0x7f` | MSI/MSI-X device vectors (32 IDT stubs) |
| `0x7e` | reserved for the `irq test` self-IPI, never allocated |
| `0x80` | native syscall gate (`int 0x80`) |
| `0xf1` | reschedule IPI |
| `0xf2` | TLB-shootdown IPI |
| `0xff` | LAPIC spurious interrupt |

Every delivered vector increments a per-vector counter. The `irq` shell
command prints those counters, the legacy source (PIC or IOAPIC), the IOAPIC
mask/route state and the live LAPIC ISR/IRR/EOI counters.

Evidence: `kernel/src/idt.rs` (`init`, `interrupt_dispatch`),
`kernel/src/irq.rs` (`LEGACY_VECTOR_BASE`, `MSI_VECTOR_BASE`,
`SELFTEST_VECTOR`).

## 8259 PIC baseline and the PIT

`kernel/src/pic.rs` remaps the master to vector base `0x20` and the slave to
`0x28`, programs the slave on IRQ2 and starts with all 16 lines masked.
Drivers request a line through `irq::enable_irq`; until IOAPIC routing is
available that simply unmasks the PIC line. Spurious IRQ7/IRQ15 are detected
through the PIC in-service register and dropped; a spurious slave IRQ still
EOIs the master.

The PIT is programmed at **1000 Hz** (channel 0, mode 2) and stays on ISA IRQ0
through the 8259 into the BSP LAPIC's LINT0 ExtINT input. It is never moved to
the IOAPIC. Its vector is `0x20`.

* PIC-sourced legacy vector: the kernel EOIs the PIC before running the device
  handler.
* IOAPIC-sourced legacy vector: the handler runs first, then the LAPIC is
  EOId once.
* MSI/MSI-X vector: the registered handler runs, then the LAPIC is EOId once.
* LAPIC timer/reschedule/TLB vectors EOI before their handler work; the
  spurious vector does not EOI.

The PIT handler is also the kernel's polling point:

```
pit::on_irq:
  ticks += 1
  serial_input::poll()
  virtio_input::poll()
  usb::poll()
  sched::on_tick()
  smp::print_stats() every two seconds when more than one CPU is online
```

There is no HPET driver. `CLOCK_MONOTONIC` is the TSC calibrated against the
PIT, with the delivered IRQ0 count as the pre-calibration base; wall-clock
time comes from the CMOS RTC and is adjusted by the PIT.  PIT deadlines and
the Linux monotonic clock deliberately share this one time base, so a relative
timeout cannot expire early when TCG drops 8254 edges.

Evidence: `kernel/src/pic.rs`, `kernel/src/pit.rs`, `kernel/src/idt.rs`
(`irq`, `run_legacy_handler`), `kernel/src/main.rs`.

## Local APIC (xAPIC)

`kernel/src/apic.rs` forces xAPIC mode by clearing `IA32_APIC_BASE[10]` and
setting bit 11, validates the MMIO base, and maps that page uncached. It
enables the local APIC with spurious vector `0xff`, TPR 0, and masks the LVT
error entry. On the BSP, LINT0 is programmed as ExtINT and unmasked so the
8259/PIT path survives; masking it would silently stop IRQ0. LINT1 is masked.

Each application processor runs its own `idt::load`, forces xAPIC, masks
LINT0/LINT1 (the PIC belongs to the BSP), calibrates its local APIC timer
against the BSP-measured TSC, and programs a periodic timer at the scheduler
rate. The BSP keeps the PIT; APs use `VEC_TIMER` for their scheduler ticks.
Interrupts are not delivered to APs from any device.

IPIs are xAPIC fixed-delivery messages: `VEC_RESCHED` (`0xf1`) and `VEC_TLB`
(`0xf2`) are sent to a named APIC ID; AP bring-up uses INIT-SIPI-SIPI. The
`irq test` command sends a self-IPI to `0x7e`, waits for the counter to
advance, and prints the delta plus the live ISR/EOI state.

Evidence: `kernel/src/apic.rs` (`force_xapic`, `init_local`, `connect_pic`,
`send_self_ipi`, `start_timer`), `kernel/src/smp.rs`,
`kernel/src/sched.rs` (`ap_start`), `docs/SMP.md`.

## IOAPIC discovery and ISA routing

`kernel/src/acpi.rs` parses MADT records 0 (Processor Local APIC), 9 (Local
x2APIC), 1 (IOAPIC), 2 (Interrupt Source Override) and 5 (LAPIC address
override). It records up to 8 IOAPICs with ID, MMIO address and GSI base, and
up to 32 ISA overrides with bus, source IRQ, GSI and flags. Override flags use
the MPS INTI encoding: bits 0-1 polarity (`3` = active low), bits 2-3 trigger
(`3` = level).

`kernel/src/ioapic.rs` is a bounded route table:

* Every MADT IOAPIC is validated: 4 KiB aligned, `base + 0x1000` inside the
  identity-mapped physical range, and not overlapping a `MEM_USABLE` range
  (a firmware pointer into RAM is rejected).
* `IOAPICVER`/`IOAPICID` are read; entries are `VER[23:16] + 1`, accepted only
  for 1..=240. An all-ones version means the device did not respond and is
  ignored.
* All redirection entries are masked before any route is enabled. Selector and
  window accesses are serialised with an IRQ-safe spin lock. A redirection
  entry is written masked first, then the destination/vector, then unmasked.
* At most **8 IOAPICs** and **8 routes** are tracked. QEMU q35 reports one
  IOAPIC (`id 0`, `0xfec00000`, GSI base 0, 24 entries).
* Only ISA IRQ1 (PS/2 keyboard), IRQ4 (COM1 when `serial_input::present()`)
  and IRQ12 (PS/2 mouse) are routed. Each keeps its ISA vector: `0x21`, `0x24`
  and `0x2c`. The IRQ4 route is skipped when no UART is present.
* Before a route is enabled, the corresponding 8259 line is masked, so one
  byte/edge can only be consumed by one controller. For a routed line the
  IOAPIC source is selected before the final unmasked redirection write, so a
  deliverable vector is never mistaken for a PIC vector.
* `irq poll` masks the routed IOAPIC entries, restores the PIC lines and marks
  the source as `pic`; `irq legacy` reverses it. The PIT is unaffected because
  it has no IOAPIC route. ATA never enables IRQ14/15, so no ATA route exists.
* `irq` prints, per line, IRQ, GSI, vector, polarity, trigger, source, mask
  state and count, plus `ioapicN: ... entries= masked=` and the LAPIC
  `isr`/`irr`/`eoi` state. `irq test` is the self-IPI check.

The IOAPIC and LAPIC pages are accessed through the kernel identity map and
rely on firmware MTRRs marking `0xfec00000`/`0xfee00000` uncached. There is no
explicit PCD remap for those low pages.

Evidence: `kernel/src/acpi.rs` (`iso_for_irq`, `ioapic_*`),
`kernel/src/ioapic.rs` (`validate_base`, `mask_all`, `add_route`,
`apply_irq`, `set_mode`), `tests/irq/irq_test.py`.

## PCI MSI/MSI-X

`kernel/src/msi.rs` walks the PCI capability list only when status bit 4 is
set. Pointers must be dword aligned and inside `0x40..0xff`; the chain is
limited to **48** entries and a seen-bitmap terminates cycles. Both MSI
(type `0x05`) and MSI-X (type `0x11`) capabilities are decoded.

* MSI: 32/64-bit message address, optional per-vector masking, multi-message
  capable field. The driver programs one vector with `MME = 0`; no steering.
* MSI-X: up to **2048** table entries (`min((ctrl & 0x7ff) + 1, 2048)`), table
  BIR/offset and PBA BIR/offset. Validation requires the table and PBA to be
  in the caller's memory BAR, the table extent
  `table_offset + n * 16` and the PBA extent
  `pba_offset + ceil(n/64) * 8` inside the BAR size, and the same BIR as the
  mapped BAR. A table in a different BIR is rejected rather than touched.
* Programming order: set the MSI-X function mask and clear enable, mask entry
  0, write message address `0xfee00000 | (BSP_APIC_ID << 12)` and the vector
  as data, unmask entry 0, clear the function mask and set enable. MSI writes
  the address/data and sets enable with `MME = 0`. For NVMe, the PCI command
  Interrupt Disable bit is cleared before the device can assert.
* Disable masks the MSI-X function/clears enable, or clears the MSI enable bit.
  `reenable_msix` flips the function mask/enable bits without rewriting the
  table, which is what `nvme irq on` uses.

Vectors `0x60..0x7f` have dedicated IDT stubs (32 stubs) that share the
`TrapFrame` ABI with `isr.s`. The allocator is a single lock-protected
first-fit over that range and skips `0x7e`, leaving **31 allocatable vectors**.
`0x7e` is reserved for the self-IPI. A stray or unclaimed MSI vector is
counted and EOId, not a kernel panic.

Evidence: `kernel/src/msi.rs` (`probe`, `msix_table`, `enable_msix`,
`enable_msi`, `disable`, stub assembly), `kernel/src/irq.rs`
(`alloc_vector`, `free_vector`), `tests/irq/irq_test.py`.

## NVMe: interrupt-driven completion with a polled fallback

`kernel/src/nvme.rs` uses one admin queue pair and one I/O queue pair. After
the controller is ready it tries MSI-X, then MSI, and otherwise leaves
`INTMS` fully masked and polls. A single vector (normally `0x60`, the first
free) is allocated for both queues, with the BSP LAPIC as destination. There
is no per-queue vector, no MSI-X multi-vector mode and no steering.

* `CREATE CQ` sets `IEN` only when a live vector exists.
* `submit` always polls the completion queue for the phase-tagged CQE. When a
  vector is live and interrupts are enabled (`IF=1`), it executes `hlt`
  between polls; a lost interrupt still wakes on the 1 kHz PIT and the next
  poll consumes the CQE. With no vector or `IF=0` it stays in a bounded
  spin/poll loop. Thus the polled path is both the fallback and the actual
  completion mechanism; the interrupt only avoids busy-waiting.
* The registered handler (`nvme_irq`) increments an atomic hardware-interrupt
  counter and returns. It does not touch the controller or the driver lock.
  The EOI is issued by `idt.rs` after dispatch.
* A timeout masks the function (`nvme irq off` state) and marks the I/O queue
  unusable; a single command that observes more than **8** interrupts is
  treated as a storm and masks the vector. `nvme irq on` reprograms the table
  and re-enables the function.
* `nvme info` reports MSI-X/MSI/polled mode, vector, irq/polled completion
  counts, storm count, `hlt` vs poll-spin waits and hardware IRQs. `irq`
  reports the vector counter and EOI count.

QEMU 8.2's NVMe function advertises MSI-X with a valid table/PBA inside its
BAR, so the init log shows MSI-X on vector `0x60`. Admin commands
issued during boot can complete before the first interrupt arrives and are
then counted as polled; I/O commands use the `hlt` path.

Evidence: `kernel/src/nvme.rs` (`enable_irq`, `submit`, `check_irq_health`,
`nvme_irq`, `reset_irq_stats`), `kernel/src/idt.rs` (MSI branch),
`tests/irq/irq_test.py`.

## Polled devices

Interrupt-driven sources are the PS/2 keyboard/mouse, the serial UART (IRQ4
with a PIT-polled fallback), the PIT, NVMe when MSI/MSI-X is live, one optional
e1000e MSI-X notification vector, and IPIs.  Network packets are still drained
by polling; the e1000e handler only acknowledges ICR and counts causes.  All
remaining drivers are polled:

| Device | Poll source | Notes |
|---|---|---|
| virtio-tablet | PIT, every tick | queue drained and refilled, no MSI-X |
| USB xHCI | PIT, every tick | root ports every 10 ticks, hubs every 200 |
| ATA DMA/PIO | caller polling of `BMIDEA`/status | IRQ14/15 never enabled |
| AHCI | caller polling, `SpinLock` | no MSI, PIT/scheduler stay alive |
| virtio-blk/net | caller used-ring polling | queue MSI-X vector written `0xffff` |
| Intel HDA | `audiomix` task every 5 ticks | no interrupt completion |
| virtio-gpu | caller used-ring polling | no MSI/MSI-X |
| e1000, virtio-net, RTL8139 | network stack callers | e1000e may use one MSI-X vector for notification; packet work is polled |
| NVMe fallback | `submit` polling | after timeout/`irq off`/no capability |

The virtio transport is explicit: `setup_queue` writes `0xffff` to the queue
MSI-X vector register and never enables MSI-X, and `notify` uses the queue
notification area only. The capability parser in `msi.rs` is generic, but no
virtio function calls it. There is therefore no virtio MSI-X path to test.

The PIT polling model is what makes USB hotplug work without an interrupt
endpoint: every 1 kHz tick drains the xHCI event ring, every 10 ms scans root
`PORTSC` for connect/change bits, and every 200 ms issues `GET_PORT_STATUS` to
each hub port. A connect resets/enumerates; a disconnect removes the subtree.
See [DRIVERS](DRIVERS.md) for the storage-removal `EBUSY`/`OFFLINE` rules.

Evidence: `kernel/src/pit.rs`, `kernel/src/usb.rs` (`poll`,
`ROOT_POLL_TICKS`, `HUB_POLL_TICKS`), `kernel/src/virtio.rs`
(`setup_queue`, `notify`), `kernel/src/e1000.rs`, `kernel/src/hda.rs`,
`kernel/src/audio.rs`, `kernel/src/drm.rs`.

## Diagnostics

```
irq                    mode, MSI vector count, EOI count, IOAPIC route table,
                       legacy/MSI counters, LAPIC ISR/IRR
irq vectors            same tables plus unexpected nonzero vectors
irq reset              zero vector/EOI and NVMe completion counters
irq legacy             route ISA IRQ1/4/12 through the IOAPIC (default)
irq poll               mask those IOAPIC entries, restore PIC delivery
irq test               self-IPI to 0x7e; prints count/delta/EOI/ISR/IF
nvme info              MSI kind/vector and completion/wait counters
nvme irq off|on|status mask, reprogram or report the NVMe function
```

`lapic.isr` printing `0x00000000` after a command is the check that no
in-service bit was left set by a missing EOI. `irq test` also prints
`entry if=1` as a check that console printing did not leave
interrupts disabled in the caller.

Evidence: `kernel/src/irq.rs` (`command`, `self_test`),
`kernel/src/nvme.rs` (`cmd_irq`, `print_info`).

## Limits

* **No x2APIC destination mode.** MSI and IOAPIC destinations use the 8-bit
  xAPIC destination field. A BSP APIC ID above 255 leaves the PIC in charge
  and `irq` reports IOAPIC routing unavailable.
* **No IOMMU interrupt remapping** (VT-d/AMD-Vi). MSI is not safe behind an
  active remapping unit; firmware must leave the IOMMU off or transparent.
  The platform report (`boot.iommu.vtd ... intremap=0 ecap_ir=1`) states the
  unit's IR capability separately from the kernel not programming an IRT.
* **No interrupt steering or affinity in the drivers.** Every driver vector
  targets the BSP LAPIC; APs own only their local timer and receive
  reschedule/TLB IPIs.  `kernel/src/msix.rs` can program an arbitrary MSI-X
  entry and move a live vector to an AP, and `make test-platform` proves it
  with the `edu` device (`msix affinity 1` -> 8 delivered on CPU1, 0 on the
  BSP), but no shipped driver uses multi-vector steering yet.
* **One NVMe completion vector** shared by the admin and I/O queues. No
  multi-vector per queue, interrupt coalescing or per-CPU completion queues.
* **No MSI-X table remapping** when the table is in a different BIR than the
  BAR the driver mapped; such a device falls back to MSI or polling.
* **No level-triggered PCI link routing** beyond what an ISA source override
  specifies. The PIT remains on the PIC/ExtINT path, not the IOAPIC. ATA, AHCI
  and virtio never route an interrupt.
* **No interrupt sharing framework.** Legacy handlers are a fixed match on
  IRQ0/1/4/12; an unhandled legacy IRQ is counted but has no dynamic handler.
* **No HPET.** The PIT is the only periodic timer on the BSP; APs use the
  calibrated local APIC timer.
* **IOAPIC/LAPIC pages rely on firmware MTRRs** for uncached access; there is
  no explicit PCD mapping for the low MMIO pages.
* **Firmware handoff assumption:** the IOAPIC is taken over after ACPI parsing,
  and all redirection entries are masked at init. Firmware that leaves a
  legacy vector unmasked on an IOAPIC before that point is outside the
  supported handoff; QEMU hands off masked.
* **No physical-hardware validation.** MADT quirks, IOAPIC variants, x2APIC
  and IOMMU behaviour on real machines are untested. QEMU 8.2.2 TCG is the
  test bench.

## Tests

`make test-irq` (`tests/irq/irq_test.py --mode both`) boots q35 with an IDE
boot image and an NVMe scratch image on BIOS and UEFI and checks:

1. MADT IOAPIC/override boot lines and the three ISA routes (`irq1 -> gsi1
   vec 0x21`, `irq4 -> gsi4 vec 0x24`, `irq12 -> gsi12 vec 0x2c`, all
   active-high edge on QEMU).
2. Boot summary `legacy IOAPIC routing on, PIT on PIC/ExtINT`, NVMe MSI-X on
   vector `0x60`, and LAPIC ISR clear.
3. `irq test` self-IPI delivery, `IF=1`, counter delta and `isr=0`.
4. `nvme selftest`/read/write advance the MSI-X counter; EOI count is at least
   the MSI count; no timeouts; storm count 0; at least four `hlt` waits.
5. `sendkey shift` advances IOAPIC vector `0x21` without inserting shell text;
   the IRQ12 route is reported (mouse movement is best-effort because QEMU's
   PS/2 mouse only streams after the guest enables it).
6. `nvme irq off` gives `0 irq / >=1 polled`, the MSI counter stays 0, and
   `nvme irq on` restores `MSI-X vector 0x60; >=1 irq, 0 polled`.
7. `irq poll` reports `mode=poll` and `src=pic (ioapic masked)`; serial input
   still works; `irq legacy` restores `src=ioapic`.
8. A no-NVMe boot still routes the IOAPIC, passes `irq test`, reports no
   vector allocation and no panic.

`make test-smp` boots `-smp 1` and `-smp 4` and checks each AP's xAPIC timer
calibration and per-CPU timer interrupts, which is the evidence for AP-owned
LAPIC timers. The general `make test` suite covers the PIT and serial console
paths on BIOS and UEFI; keyboard/interrupt input is covered by `test-irq`,
`test-usb` and `test-evdev`.

## Evidence

* `kernel/src/acpi.rs` — MADT LAPIC/x2APIC/IOAPIC/ISO parsing.
* `kernel/src/pic.rs` — 8259 remap, mask/unmask, EOI, spurious detection.
* `kernel/src/pit.rs` — 1 kHz PIT, tick counter, TSC calibration, poll fan-out.
* `kernel/src/apic.rs` — xAPIC enable, LINT0 ExtINT, EOI, self-IPI, AP timer.
* `kernel/src/ioapic.rs` — validation, masking, ISA routes, legacy/poll modes.
* `kernel/src/msi.rs` — capability walk, MSI-X table validation, programming,
  32 IDT stubs.
* `kernel/src/nvme.rs` — MSI-X/MSI setup, `hlt` wait, polling fallback, storm
  guard, diagnostics.
* `kernel/src/idt.rs` — vector map, dispatch, EOI discipline.
* `tests/irq/irq_test.py`, `tests/smp/smp_test.py`, `Makefile`
  (`test-irq`, `test-smp`, `test`).
