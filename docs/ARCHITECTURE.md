# FerrumOS architecture

FerrumOS is a monolithic 64-bit x86_64 operating system written in `no_std`
Rust. It is not a Linux kernel and does not use a Linux VM: no third-party
kernel crates, no libc. Its load address is non-relocatable physical
`0x01000000` (16 MiB), immediately above the `4..16 MiB` physical window used
by Linux-ABI user images. Both
firmware loaders enter long mode, jump there, and pass a 128-byte `BootInfo`
structure in `RDI`.

The test machine is QEMU under TCG; this workspace has no `/dev/kvm`. No
physical-hardware validation is claimed. Userland is freestanding Rust built
with the host `rustc`, linked at `0x10000400000` (1 TiB + 4 MiB), and uses the
native ABI (`syscall` v2, with legacy `int 0x80`). Linux x86_64 binaries are a
separate ABI and a separate loader.

Related: [BUILDING.md](BUILDING.md), [MEMORY.md](MEMORY.md), [IRQ.md](IRQ.md),
[SMP.md](SMP.md), [SYSCALL_ABI.md](SYSCALL_ABI.md), [LINUX_ABI.md](LINUX_ABI.md),
[FILESYSTEM.md](FILESYSTEM.md), [DRIVERS.md](DRIVERS.md), [GRAPHICS.md](GRAPHICS.md),
[NETWORKING.md](NETWORKING.md), [SECURITY.md](SECURITY.md).

## Boot flow

Two independent loaders produce the same handoff ABI; neither depends on the other.

### BIOS path

```
LBA 0            stage1.S   512-byte MBR, partition table, 0x55AA
LBA 1 .. 64      stage2.S   32 KiB window, runs at physical 0x8000
LBA 2048 ..      FAT32 ESP  type 0xEF, 65 MiB slot
LBA 135168 ..    FFS2       type 0x99, 384 MiB data partition
LBA 921600 ..    kernel     current images: after the data partition
```

1. **stage1** (`boot/stage1.S`, real mode at `0x7C00`) requires INT 13h
   extensions (`AH=0x41`, `BX=0x55AA`), reads 64 sectors from LBA 1 to
   `0000:8000`, and jumps there. The MBR carries both partition entries.
2. **stage2** (`boot/stage2.S`, linked at `0x8000`) initialises COM1, enables
   A20, collects E820 at `0x6800`, scans for the RSDP, and loads the kernel in
   64-sector chunks through a `0x10000` bounce buffer into `0x01000000`. It
   follows the LBA in its header, patched at file offset `0x1F00` (linear
   `0x9F00`): `KERN`, LBA, sector count and `load_addr`. stage2 rejects a
   kernel starting below 16 MiB, exceeding 80 MiB, or claiming over 131,072
   sectors.
3. stage2 tries VBE (else VGA text), builds `BootInfo` at `0x6000` and a
   `0..4 GiB` 2 MiB identity map at `0x70000..0x75FFF`, enters long mode with
   `RSP = 0x90000`/`RDI = 0x6000`, and jumps to `0x01000000`. The kernel
   replaces those tables at `vmm::init`.

### UEFI path

`boot/uefi/loader.c` is a freestanding PE32+ application built with clang and
`lld-link`; it does not use EDK2 or gnu-efi.

1. It opens its own volume, reads `\kernel.bin`, and claims the kernel window
   at `0x01000000` with one contiguous 64 MiB `AllocateAddress` when free. If
   OVMF owns ACPI NVS/runtime pages inside, it claims conventional runs,
   stages the image below 4 GiB, calls `ExitBootServices`, and copies up.
2. Fixed structures: `BootInfo` at `0x7000`, memory map at `0x8000`,
   trampoline at `0x30000`, eight page-table pages at `0x40000`, scratch stack
   ending at `0x90000`.
3. It builds a 4 GiB identity map with 2 MiB pages and a spare 1 GiB window
   when GOP starts above 4 GiB, selects a 32-bpp RGBX/BGRX or BitMask mode
   (1024x768 / 1280x800 / 800x600 fallbacks), and finds the ACPI 2.0 or 1.0
   RSDP in the configuration table.
4. It converts the UEFI map to 24-byte entries (coalesced into a 128-entry
   buffer; filling it is fatal), calls `ExitBootServices` in an allocation-free
   loop that retries a stale map key, then runs the position-independent
   trampoline: clear interrupts/direction flag, drop `CR4.PGE`,
   `CR3 = 0x40000`, `RDI = 0x7000`, `RSP = 0x90000`, jump to `0x01000000`.

Evidence: `boot/stage1.S`, `boot/stage2.S`, `boot/uefi/loader.c`,
`boot/uefi/trampoline.S`, `boot/uefi/bootinfo.h`, `tools/build_boot.sh`,
`tools/mkdisk.py`, `tools/build_uefi.sh`; `make test` (BIOS/UEFI), `make verify`.

`tools/mkdisk.py` builds a 512 MiB sparse hybrid image. It nominally writes
the kernel at LBA 128, ESP at 2048 and FFS2 at 135168; `make` then runs
`tests/net/fix_layout.py`, which moves the kernel after the data partition
when the 64 MiB ESP and kernel cannot fit in front of it, patches the stage2
header and rewrites the MBR. Current images use kernel LBA 921600. The data
payload must start with `FFS2\r\n\0\0`; the kernel flat binary is capped at
64 MiB. Evidence: `tools/mkdisk.py` (`KERNEL_LBA`, `ESP_LBA`, `FS_LBA`),
`tests/net/fix_layout.py`, `Makefile` (`ESP_MB := 64`, `FS_MB := 384`),
`make verify`.

## Boot handoff ABI

`BootInfo` is 128 bytes and `repr(C)`. The kernel copy is
`kernel/src/bootinfo.rs`; the loader copy is `boot/uefi/bootinfo.h` with
`_Static_assert(sizeof(BootInfo) == 128)`.

| Offset | Type | Field | Meaning |
|-------:|------|-------|---------|
| 0 | `u64` | `magic` | `0x534F4D5552524546` = `FERRUMOS` little-endian |
| 8 | `u32` | `boot_type` | 1 = BIOS, 2 = UEFI |
| 12 | `u32` | `version` | 1 |
| 16 | `u64` | `kernel_phys` | must be `0x01000000` |
| 24 | `u64` | `kernel_size` | reserved bytes; both loaders pass 64 MiB |
| 32 | `u64` | `memmap_ptr` | physical pointer to `MemMapEntry[]` |
| 40 | `u32` | `memmap_count` | 1..=256 in the kernel validator |
| 44 | `u32` | `memmap_stride` | must be 24 |
| 48 | `u64` | `fb_addr` | physical framebuffer, 0 if none |
| 56..84 | `u32` x8 | `fb_width`, `fb_height`, `fb_pitch`, `fb_bpp`, `fb_red_mask`, `fb_green_mask`, `fb_blue_mask`, `fb_present` | geometry, channel masks and validity flag (32 bpp only) |
| 88 | `u64` | `rsdp` | physical ACPI RSDP, 0 if unknown |
| 96 | `u64` | `tsc_hz` | loaders pass 0; the kernel calibrates |
| 104 | `u64[3]` | `reserved` | zero |

Each `MemMapEntry` is 24 bytes: `u64 base`, `u64 len`, `u32 kind`,
`u32 attr`. The kernel rejects bad magic/version/stride/count, a null map,
a base other than `0x01000000`, a size below 1 MiB, and overflow.

Memory-map types: 1 = usable (`EfiConventionalMemory`), 2 = reserved
(everything else, including boot services and loader memory), 3 = ACPI reclaim,
4 = ACPI NVS, 5 = bad. The kernel never reclaims firmware memory: ACPI
reclaim/NVS and boot-services ranges stay reserved. `pmm::init` additionally
reserves the low 1 MiB, the kernel window `0x01000000..0x05000000`, the
`4..16 MiB` Linux low window, the `BootInfo` and memory-map pages, the
framebuffer range, and the PMM metadata.

Evidence: `kernel/src/bootinfo.rs`, `boot/uefi/bootinfo.h`,
`boot/stage2.S` (`build_bootinfo`), `kernel/src/pmm.rs` (`pmm::init`).

## Kernel entry and initialisation

`kernel/src/entry.s` runs with paging already on:

`_start` clears interrupts and the direction flag, saves `RDI` (BootInfo) in
`r15`, clears `CR0.EM`/`CR0.TS` and sets `CR0.MP`, enables
`CR4.OSFXSR | CR4.OSXMMEXCPT`, runs `fninit` with `MXCSR = 0x1F80`, zeroes
`.bss` (static page tables, scheduler tables, PMM state, every `static mut`),
sets `RSP = __stack_top` (512 KiB boot stack), and calls `kernel_main(bi)`.

`kernel_main` prints the handoff line, validates `BootInfo`, dumps the memory
map, then initialises subsystems in a load-bearing order:

| Order | Modules | Why |
|------:|---------|-----|
| 1 | `serial` | earliest output, no dependencies |
| 2-4 | `vmm::init`, `pmm::init`, `vmm::init_high` | low 8 GiB identity map; PMM metadata below 8 GiB; extend to 64 GiB (slow path needs the PMM) |
| 5-7 | `frame::init`, `console::init`, `heap::init` + `stress(32)` | frame metadata from the PMM; framebuffer console; slab caches and boot sanity check |
| 8 | `gdt::init`, `idt::init`, `linux::init` | per-CPU GDT/TSS, exception gates, SYSCALL MSRs (GDT selectors must exist) |
| 9-11 | `irq`, `pic`, `pit`, input devices, `cpu::sti`, `calibrate_tsc` | legacy routing, 1000 Hz tick, TSC calibration with interrupts on |
| 12-13 | `usb`, `drm`, `hda`, `vfs::init` | optional devices before device nodes; initrd and `/tmp`, `/dev` |
| 14-16 | `acpi::init`, `print_topology`, `smp::init`, `ioapic::init` | RSDP/MADT/FADT/DSDT; APs wait for the scheduler; IOAPIC after the BSP LAPIC |
| 17-18 | `net`, `nvme`, `ahci`, `diskfs::init` -> `mount_boot` | controllers; auto-mount FFS2 at `/disk` and FAT32 at `/esp` |
| 19-21 | `sched::init`, `smp::release_aps`, `sched::start` | idle tasks and shell; release APs only after their idle tasks exist; never returns |

The PMM needs the VMM (bitmaps are physical addresses); `init_high` needs the
PMM (2 MiB fallback page directories); `sched::init` needs `smp::init` (one
idle task per online AP), and APs spin on `START_SCHED` until `release_aps`.

Current build facts from the linked ELF:

```text
__kernel_start = 0x01000000
__kernel_end   = 0x02078000
__stack_top    = 0x020f8000
build/kernel.bin = 13,716,064 bytes
```

The image, BSS, and boot stack span 16.97 MiB of the 64 MiB growth
bound. The linker asserts `__kernel_start == 0x01000000` and
`__stack_top <= __kernel_start + 0x04000000`; both pass.

Evidence: `kernel/src/entry.s`, `kernel/src/main.rs`, `kernel/linker.ld`;
`nm` on `kernel/target/x86_64-unknown-none/release/ferrum-kernel`;
`make test` and `make verify`.

## Virtual memory

`kernel/src/vmm.rs` maintains a static, page-aligned kernel `PML4`. The
kernel executes from its physical address; there is no higher-half kernel
text. The design bedrock is `phys_to_virt(pa) == pa` for all managed physical
memory up to the 64 GiB ceiling.

| PML4 entry | Virtual range | Contents |
|-----------:|---------------|----------|
| 0 | `0x0000_0000_0000_0000` .. `0x0000_000F_FFFF_FFFF` | identity map of `0..64 GiB` |
| 2 | `0x0000_0100_0000_0000` .. | native user image/heap/mmap (`USER_BASE`) |
| 4 | `0x0000_0200_0000_0000` .. | native framebuffer mapping (`USER_FB_BASE`) |
| 256 | `0xFFFF_8000_0000_0000` .. | kernel stacks, 512 GiB |
| 288 | `0xFFFF_9000_0000_0000` .. | benchmark-only 4 KiB alias window |
| 384..=394 | `0xFFFF_C000_0000_0000` .. | device MMIO windows, one PML4 slot each |

`vmm::init` maps the first 8 GiB with 2 MiB huge pages
(`PRESENT | WRITE | GLOBAL`) using eight static page directories. It installs
the kernel-stack PDPT at PML4[256], enables `EFER.NXE`, `CR4.PGE`, and
`CR4.SMEP`/`SMAP`/`PCIDE` when the CPU supports them, sets `CR0.WP`, and loads
the new `PML4`.

`vmm::init_high` extends the same PDPT to `PHYS_MAX = 64 GiB`, using 1 GiB
pages when CPUID.80000001H:EDX.PDPE1GB and `CR4.PSE` are available; otherwise
it allocates 56 page directories from the PMM (below 8 GiB) and maps 2 MiB
pages. The boot log states which leaf size is in use.

`KSTACK_BASE = 0xFFFF_8000_0000_0000`, `KSTACK_SLOT = 64 KiB`, 320 slots (follows `sched::MAX_TASKS`).
`map_kstack(slot)` maps pages `1..16` of the slot with
`PRESENT | WRITE | NX`; page 0 is left unmapped as a guard page. The initial
`%rsp` is `base + 64 KiB`. Overflow hits the guard and faults in kernel mode,
which is a panic rather than silent corruption.

### Protection and PCID

- User pages are `PRESENT | USER`, `WRITE` only for writable segments, `NX`
  unless executable; kernel mappings are supervisor-only. CR0.WP honors
  read-only supervisor pages. SMEP blocks ring-0 execution of user pages; SMAP
  blocks implicit supervisor access to user virtual addresses, while explicit
  user copies use the identity map after a page-table check.
- The kernel's own identity map is RW and executable for all RAM; it does not
  split text/rodata into RX/NX leaves. The Linux PML4 builds a finer
  supervisor view (text RX, rodata NX, data/BSS/stack RW+NX); see
  [LINUX_ABI.md](LINUX_ABI.md).
- Each live address space gets a unique nonzero PCID when PCID+INVPCID exist;
  the kernel PML4 uses PCID 0. A switch changes only the tag when the PML4 base
  is unchanged; a full flush uses INVPCID type 2 because `MOV CR3` does not
  invalidate with `CR4.PCIDE=1`. There is no KPTI.

`map_page`/`unmap_page` walk four levels and allocate intermediate tables
through a caller closure. They refuse to split a `HUGE` entry; a 4 KiB request
inside a 2 MiB identity page returns false. `walk`/`translate` are read-only
traversals used by ELF loading, user copies and diagnostics. `flush_tlb` uses
INVPCID when PCID is enabled and a CR3 reload otherwise. `map_alias_4k` is a
benchmark-only 4 KiB mapping in PML4[288], bounded to 512 GiB virtual; the
benchmark uses at most 256 MiB. No other subsystem uses that slot.

Evidence: `kernel/src/vmm.rs` (`PHYS_MAX`, `KSTACK_*`, `init`, `init_high`,
`map_page`, `walk`, `pcid_*`), `kernel/src/cpu.rs`; `make test-pmm`,
`tests/perf/run_bench.py` for the alias benchmark. Detailed PMM/page-cache
measurements belong to [MEMORY.md](MEMORY.md).

## Physical memory

`kernel/src/pmm.rs` is an order-based buddy allocator with per-CPU order-0
caches. It manages 4 KiB pages from the highest usable physical address,
capped at 64 GiB. Orders `0..=24` cover a 64 GiB block; the public contiguous
API is capped at `MAX_CONTIG_PAGES = 65536` pages (256 MiB).

- An exact allocation bitmap records every page; a state byte distinguishes
  free-block orders, interior, cached, reserved and allocated pages; per-order
  block-start bitmaps make split/coalesce cheap.
- Sixteen per-CPU caches hold up to 64 order-0 pages each and refill 32 at a
  time, bounding memory stranded outside the global lists.
- Metadata is one boot reservation at 32 MiB when possible (never below
  16 MiB), addressable by the initial 8 GiB identity map. Reservations: first
  1 MiB; kernel `0x01000000..0x05000000`; `4..16 MiB` Linux window;
  `BootInfo`, memory map, framebuffer, PMM metadata.
- There is no per-page refcount in the PMM. `free_page` refuses reserved
  pages and reports double frees; freeing a mapped page is a caller bug.
  Shared/COW/page-cache ownership uses the dense frame database in
  `kernel/src/frame.rs`, one 16-byte record per managed frame, allocated from
  the PMM at boot. `alloc_contig` drains caches before allocating so pages can
  coalesce.

The frame database is initialised in `kernel_main`; its owner/flags fields and
the VFS page-cache LRU cover shared, COW and cache-backed pages. See
[MEMORY.md](MEMORY.md) for the full allocator/frame/page-cache contract.

Evidence: `kernel/src/pmm.rs` (`MAX_ORDER`, `CACHE_PAGES`, `init`),
`kernel/src/frame.rs`, `kernel/src/main.rs`; `make test-pmm`
(`pmmselftest` and `pmmbench`), `tests/pmm/pmm_test.py`.

## Kernel heap

`kernel/src/heap.rs` layers Rust's global allocator on the PMM.

- **Small** (16, 32, 64, 128, 256, 512, 1024, 2048 bytes): one 4 KiB slab page
  per cache refill, 32-byte slab header, freelist threaded through objects.
- **Large** (2049 bytes .. below 2 MiB): physically contiguous pages with a
  64-byte `FERRLARG` header (size, page count, physical base).
- **Huge** (2 MiB and above): 2 MiB-aligned contiguous run, tracked in 64
  external slots and mapped by existing 2 MiB identity leaves.

A single `IrqSpinLock` serialises the heap. The slab fast path pops the current
slab freelist. `kfree` identifies slab pages by magic and large allocations by
the header before the pointer, validates alignment and guards double frees.
`krealloc` grows by allocate-copy-free. A single large allocation is capped at
`MAX_CONTIG_PAGES` (256 MiB); the huge path falls back to the legacy 4 KiB-run
path when no aligned run or tracker slot exists. `heap::stress(32)` allocates, fills, verifies, frees half and re-verifies
64 blocks per round at boot and in the self-test.

Evidence: `kernel/src/heap.rs` (`CACHE_SIZES`, `SLAB_HEADER`, `LARGE_HEADER`,
`HUGE_ALLOC_THRESHOLD`, `HUGE_SLOTS`, `alloc_huge`, `alloc_large_4k`,
`stress`), `kernel/src/main.rs`; `selftest` in `tests/cases.txt` and
`make test`.

## CPU tables, interrupts and time

### GDT and TSS

Every CPU has its own GDT and 64-bit TSS in fixed arrays of 16 entries. The
selector values are identical on all CPUs; only the TSS descriptor differs, so
one shared IDT can be loaded everywhere.

Selectors: `0x00` null, `0x08` kernel code (DPL 0, L=1), `0x10` kernel data,
`0x18` user data (DPL 3), `0x20` user code (DPL 3, L=1), `0x28` TSS (a 16-byte
system descriptor over two slots). The TSS carries `rsp0`, rewritten on every
context switch; its I/O map base is past the structure, so user code has no
port access. `gdt_load` performs `lgdt`, reloads `CS` with a far return, and
reloads `DS/ES/FS/GS/SS`.

### IDT and exceptions

`kernel/src/idt.rs` installs 256 gates from the assembly `isr_table`:

| Vector(s) | Use | Gate |
|-----------|-----|------|
| `0..31` | CPU exceptions | interrupt gate, DPL 0 (vector 3 DPL 3) |
| `32..47` | remapped legacy IRQs | interrupt gate |
| `0x41` | local APIC timer | interrupt gate |
| `0x60..0x7f` | MSI/MSI-X | interrupt gate |
| `0x80` | native `int 0x80` | interrupt gate, DPL 3 |
| `0xf1`, `0xf2` | reschedule, TLB shootdown | interrupt gate |
| `0xff` | spurious APIC | plain `iretq` |

Assembly stubs normalise the stack into a `TrapFrame` (`rax..r15`, `vector`,
`error`, `rip`, `cs`, `rflags`, `rsp`, `ss`). `interrupt_dispatch` sends
`< 32` to `exception()`: a CPL-3 fault prints `[user fault]`, error code,
`rip` and `CR2`, then kills the task with `0x80 | vector`; a kernel fault
prints registers and halts. `32..47` goes to `irq()`; spurious PIC IRQ7/IRQ15
are detected through the PIC ISR, IOAPIC routes are serviced then EOI'd on the
LAPIC, PIC routes are EOI'd on the 8259. `0x80` calls
`syscall::dispatch`; `0x41` EOIs and calls `sched::on_tick` after native
signal delivery; `0xf1` EOIs; `0xf2` EOIs, flushes the local TLB and
acknowledges; MSI vectors run one owner handler and one EOI. Any other vector
is fatal.

### PIC, IOAPIC, PIT, APIC timer, RTC

`pic::init` remaps the master to `0x20` and the slave to `0x28`, wires the
slave on IRQ2, starts fully masked, and clears pending state; drivers unmask
what they use. `pit::init` programs channel 0 in mode 2 at
`1,193,182 / 1000`, so IRQ0 fires at 1000 Hz. The PIT handler increments the
tick counter, polls serial input, virtio-input and xHCI, calls
`sched::on_tick`, and emits the SMP heartbeat every two seconds when more than
one CPU is online.

The BSP keeps the PIT/8259 path; `apic::connect_pic` routes LINT0 as ExtINT and
unmasks it, otherwise enabling the LAPIC would take the PIT away. APs mask
LINT0/LINT1 and use a periodic local-APIC timer on vector `0x41`, divide-by-1,
calibrated against the invariant TSC over a nominal 50 ms window.
`pit::calibrate_tsc` measures the TSC against 50 PIT ticks and stores `tsc_hz`.

`rtc::now` reads CMOS with the update-in-progress wait, handles BCD and
12-hour mode, and assumes a 2000-based year. `rtc::unix_ms` caches the CMOS
value and advances it with the PIT, so hot `clock_gettime` calls avoid a slow
CMOS read; NTP can reset the anchor. There is no time-zone or century model.

IOAPIC/ISA routing, MSI/MSI-X allocation and the `0xf2` shootdown protocol are
specified in [IRQ.md](IRQ.md); AP-local timer and IPI behaviour is in
[SMP.md](SMP.md).

Evidence: `kernel/src/gdt.rs`, `kernel/src/idt.rs`, `kernel/src/isr.s`,
`kernel/src/pic.rs`, `kernel/src/pit.rs`, `kernel/src/apic.rs`,
`kernel/src/ioapic.rs`, `kernel/src/msi.rs`, `kernel/src/rtc.rs`;
`make test`, `make test-irq`, `make test-smp`, `make test-audio`.

## Scheduler and tasks

`kernel/src/sched.rs` implements preemptive priority scheduling with one
global run queue and per-CPU current/idle state. `MAX_TASKS = 320`; the slot
index is the PID, so a PID is stable until the task is reaped. `Task` records
state, ABI (`0` native, `1` Linux), priority/quantum, saved `rsp`,
kernel-stack top/slot, `pml4`/PCID, FS/GS bases, FPU state, credentials,
signals, descriptor table, process identity, `pinned_cpu`, `on_cpu` and
`on_rq`.

FPU state is per-task. When the CPU advertises XSAVE and AVX, the BSP and
every AP set `CR4.OSXSAVE` and `XCR0 = x87|SSE|AVX`, and context switches use
`xsave`/`xrstor` over a 64-byte-aligned 1 KiB task slot (832 bytes are used).
CPUs without XSAVE/AVX keep the `fxsave`/`fxrstor` path. XCR0 deliberately
stops at AVX: AVX-512 state components remain disabled because the task slot
is not sized for them. Lazy switching uses `CR0.TS` and the `#NM` handler;
`fork`/`clone` copy the saved area and `execve` resets it.

States: `UNUSED=0`, `READY=1`, `RUNNING=2`, `BLOCKED=3`, `SLEEPING=4`,
`ZOMBIE=5`, `STOPPED=6` (job-control stop, resumable by SIGCONT).

There are 32 priority levels, each a FIFO linked through `Task.next`, plus a
32-bit ready bitmap, all shared by every CPU. A CPU selects the lowest
non-empty level and walks that list for the first `READY` task whose
`pinned_cpu` is `-1` or equal to the CPU; ineligible priorities are masked in
a local bitmap copy. Priorities: idle 31, shell 5, native/Linux user 10
(Linux `nice` maps to levels 7..13), SMP stress 15, default 20. Ring-3 tasks
and the shell pin to CPU 0; kernel threads use `-1` and may run on APs.

All queue, task-state, slot and idle-pointer mutations take `SCHED_LOCK`, a
raw IRQ-disabled spinlock. Lock order is
`IRQs off -> SCHED_LOCK -> PMM/VMM/heap/fdtable locks`. The scheduler never
sleeps or allocates while holding it.

### Context switch and publication

`sched_switch(prev_rsp, next_rsp)` saves `rbx, rbp, r12-r15`, stores `rsp`,
loads the incoming stack, pops the registers and returns with `RAX = 0`. Save
and restore are one asm block so no later call overwrites the return address.

The outgoing task is published through the per-CPU `pending` slot, not before
the switch: `schedule()` stores it there, switches, and the incoming path
clears `on_cpu` and enqueues it if `READY`. A task is never visible to another
CPU while its registers are still on the old stack. The switch also installs
`TSS.rsp0`, CR3/PCID, FS/GS bases and FXSAVE state.

### Preemption, idle, blocking

`on_tick` runs from the BSP PIT or an AP local-APIC timer with interrupts off.
It drains deferred wakes, wakes sleepers whose deadline passed, increments
per-CPU counters, and for a user task decrements the quantum and switches at
zero. For a kernel task it only sets `need_resched`; the switch happens at the
next explicit `schedule`/`yield_now` or, for native syscalls, at the
`preempt_point` after `int 0x80`. Kernel threads are cooperatively preempted,
not timer-preempted in arbitrary kernel code.

Each CPU has a private idle task, never queued. The idle loop re-checks the
queue before `hlt`; an enqueue sends a reschedule IPI to CPUs advertising
`idle_hint`. `wait_input` blocks for input, `sleep_ms` waits for `wake_tick`,
`wait_pid` polls child state. `task_exit` drops fd-table references, marks the
task `ZOMBIE`, records the exit code and reschedules. `reap` frees the address
space and kernel stack only after `on_cpu` clears; an unreaped zombie keeps
its slot and pages.

Kernel stacks have an 8-slot per-CPU LIFO cache. A cached slot keeps its PTEs,
so reuse costs a 60 KiB clear instead of 15 page allocations and a TLB
shootdown. When the cache is full, `reap` unmaps the stack, sends `0xf2` to
every other online CPU, waits up to 200 ms for acknowledgements, and only then
returns the physical pages to the PMM. The SMP details are in
[SMP.md](SMP.md).

#### Task-stack budget

Every task stack is a 64 KiB slot: page 0 is an unmapped guard and pages 1..15
(60 KiB) are usable.  `kernel/src/kstack.rs` paints the usable region with an
address-dependent 64-bit pattern when a slot is allocated or reused, scans for
the lowest word that differs on task reap and on demand, and keeps per-slot and
global high-water marks (8-byte resolution).  The shell command
`stack [reset|mark LABEL|trace on|off]` prints the meter, live tasks and the
most recent exit samples; `reset` repaints only below the current `%rsp`, so a
report is an absolute depth from the stack top and includes the shell command's
own frames.  Per-syscall scanning is opt-in (`trace on`) because a 60 KiB scan
on every syscall would dominate a benchmark; ordinary paths are measured from
the paint that survives until the slot is reused.

`make check-stack` (a prerequisite of `make test`) runs
`prototypes/analyze_kernel.py gate`: it sums every `sub rsp` on the deepest
direct-call chain from task entry points (shell, netd, benchmark/audio/SMP
workers, native/Linux syscall dispatch, IRQ dispatch) and fails above
`STACK_BUDGET` (48 KiB).  The estimator counts mutually exclusive branches and
does not model indirect calls, tail calls or IRQ nesting, so the gate limit is
not the full usable stack; the guard page remains the hard barrier.
`make test-stack` is the runtime counterpart and boots the BIOS image to drive
the snapshot-mount, `mount(2)`, `ps` and IPv4-fragment paths.  `check-stack`
and `test-stack` are documented in [MEMORY.md](MEMORY.md).

Evidence: `kernel/src/kstack.rs`, `kernel/src/sched.rs` (`alloc_kstack`,
`finalize_reap`, `kstack_rows`), `tests/stack/`,
`prototypes/analyze_kernel.py`; `make check-stack`, `make test-stack`.

Evidence: `kernel/src/sched.rs` (`Task`, `TASK_*`, `PRIO_LEVELS`,
`SchedLock`, `schedule`, `sched_publish_pending`, `on_tick`,
`release_kstack_cached`, `finalize_reap`), `kernel/src/sched_asm.s`;
`make test-smp`, `make test`, `make test-linux`, `make test-threads`.

## System calls

Two number tables and three instruction paths exist. The shared `syscall`
entry selects the table by task ABI; `int 0x80` is the native legacy path.

| Property | Native | Linux |
|----------|--------|-------|
| Instruction | `syscall` v2 (preferred) or `int 0x80` v1 | `syscall` |
| Gate | shared `syscall` entry or IDT vector `0x80` (DPL 3) | `IA32_LSTAR` (`linux_syscall_entry`) |
| Number table | `kernel/src/syscall.rs` | `kernel/src/linux_abi/numbers.rs` and the live match in `kernel/src/linux.rs` |
| Arguments | `rdi, rsi, rdx, r10, r8, r9` | Linux x86_64 register convention |
| Return | `rax`, negative errno on failure | `rax`, Linux `-errno` |
| Stack | TSS `rsp0` | per-task `LINUX_KERNEL_STACK_TOP` plus `swapgs` |

Native numbers run from 0 to 82; 66 is retired and not dispatched. They cover
process control (`spawn`, `spawn_ex`, `exec`, `spawn_linux`, `wait`,
`wait_status`, `kill`, sessions, process groups, signals), I/O, VFS, memory
(`brk`, `mmap`, `munmap`, `mmap_fd`), AF_UNIX IPC with `SCM_RIGHTS`, memfd,
poll sets, and introspection (`info`, `ps`, `random`, `fb_info`, `fb_map`,
`input`, `gui`, `shutdown`).

`int 0x80` dispatch refuses a caller whose trap frame is not ring 3 and refuses
a task whose `abi` is not native. The shared `syscall` entry checks
`CURRENT_ABI`: a native task that executes `syscall` is dispatched through the
native table, while a Linux task is dispatched through the Linux table. A
Linux task that executes `int 0x80` gets `ENOSYS`. The legacy native `int 0x80`
path calls `sched::preempt_point()` after the handler; the shared `syscall`
path does not, and relies on the timer for user preemption.

Every user pointer is validated against the current process's page tables.
`user::copy_to_user`/`read_user` range-check `USER_BASE..USER_LIMIT`, walk the
tables, require `PRESENT|USER` (and `WRITE` toward user memory), then copy
through the supervisor identity map. A hole fails with `EFAULT` instead of
faulting the kernel. Paths are bounded (under 128 or 256 bytes), bulk read and
write at 1 MiB, `write_file` at 4 KiB, `mmap_fd` at 32 MiB. Native strings
are length-delimited; embedded NUL bytes are rejected, so no `strnlen` runs on
a user pointer.

Evidence: `kernel/src/syscall.rs` (`SYS_*`, `dispatch`, `dispatch_raw`),
`kernel/src/linux.rs` (`linux_syscall_entry`, `init`, `LinuxRegs`),
`kernel/src/linux_abi/numbers.rs`, `kernel/src/user.rs` (`copy_to_user`,
`read_user`, `read_user_path`); `make test`, `make test-nativeapi`,
`make test-linux`, `make test-threads`.

## User address spaces and ELF loading

### Native address-space layout

| Range | Size | Purpose |
|-------|------|---------|
| `USER_BASE = 0x0000_0100_0000_0000` | 1 TiB base, PML4 index 2 | user window start |
| `USER_BASE + 0x0040_0000` | up to 16 MiB, <= 4096 pages | static ELF image |
| `USER_STACK_TOP = USER_BASE + 0x01E0_0000` | 30 MiB; 2 MiB stack below | stack top; `brk` ceiling is stack bottom - 4 KiB |
| `USER_MMAP_BASE = USER_BASE + 0x01FF_F000` | 32 MiB - 4 KiB | `mmap` start, up to the vDSO |
| `USER_VDSO_BASE = USER_BASE + 0x03FF_F000` | 4 KiB | read-only native vDSO page |
| `USER_LIMIT = USER_BASE + 64 MiB` | — | hard user VA limit |
| `USER_FB_BASE = 0x0000_0200_0000_0000` | framebuffer size | `fb_map`, PML4 index 4 |

`new_address_space()` allocates a zeroed PML4 and copies all 512 kernel PML4
entries, so native processes share the kernel identity map and kernel stacks;
isolation comes from `U/S` bits. `destroy_address_space()` walks only PML4[2]
and PML4[4], frees leaf pages (except `SHARED` leaves and framebuffer device
pages), intermediate tables, and the PML4.

`elf::load` accepts only ELF64 little-endian version 1, `ET_EXEC`,
`EM_X86_64`, 1..=32 program headers with `phentsize >= 56`, every `PT_LOAD`
inside `USER_BASE + 0x1000 .. USER_LIMIT`, total image span <= 16 MiB and
<= 4096 pages. It maps pages `PRESENT | USER | NX`, sets `WRITE` and `NX`
from segment flags, copies `p_filesz`, zeroes to `p_memsz`, and requires the
entry point in the loaded span. `brk` starts at image end.

Shipped images are linked by `user/user.ld` at `0x0000010000400000` with two
page-aligned `PT_LOAD` segments: R+X text/rodata and R+W data/BSS.
`user/validate.sh` rejects W+X segments, `PT_INTERP`/`PT_DYNAMIC`,
`DT_NEEDED`, undefined symbols, an entry outside executable memory, and an
oversized image. The default cap is 1 MiB; JS and browser builds pass larger
explicit caps.

### Linux address-space layout

Linux tasks do not use the native window. Each address space gets a private
PML4 built by `linux::build_low_pml4`:

| Range | Mapping |
|-------|---------|
| `0..4 MiB` | supervisor RW+NX huge pages (firmware/VGA) |
| `4..16 MiB` (`LOW_START..LOW_END`) | six private 4 KiB page tables, user, for low images |
| `16 MiB..1 GiB` | supervisor identity pages; kernel image/text split RX, rodata R+NX, data/BSS/stack RW+NX |
| `1..64 GiB` | supervisor 1 GiB identity leaves, NX |
| `PML4[255]` | Linux user stack tree |
| `PML4[256]` | shared kernel-stack tree |
| `PML4[384..=394]` | shared device MMIO windows |

Linux low images load at `0x400000`; the in-tree dynamic loader is at
`0xE00000` (`LD_BASE`), and `brk` is capped at `0xDFF000`. The user stack top
is `0x0000_7fff_ffff_f000` with a 2 MiB stack. The high mmap arena grows down
from `0x0000_7f00_0000_0000` to `0x0000_4000_0000_0000`; one mapping is capped
at 256 MiB. `fork`/`vfork`/`execve`, glibc pthreads, demand-paged anonymous
mappings with zero-fill faults, COW `fork`, file-backed `mmap` through the
page cache and the high arena are implemented; the ELF loader itself is eager.

Linux exec ASLR M1 randomizes the initial stack base, high-mmap cursor, PIE/
`ET_DYN` bias and `ld.so` base within bounded ranges; static `ET_EXEC` stays at
`0x400000`, `ADDR_NO_RANDOMIZE` selects the deterministic layout, and native
images remain fixed. See [SECURITY.md](SECURITY.md) and [LINUX_ABI.md](LINUX_ABI.md).

Native anonymous mappings and stacks are eager zeroed pages
(`user::map_range`). Linux anonymous mappings are demand-paged; file-backed
mappings use the bounded RAM-derived 32–192 MiB page cache. See [MEMORY.md](MEMORY.md) and
[LINUX_ABI.md](LINUX_ABI.md).

Evidence: `kernel/src/user.rs` (`USER_*`, `new_address_space`,
`destroy_address_space`, `map_range`, `spawn_env`), `kernel/src/elf.rs`,
`kernel/src/linux.rs` (`LOW_*`, `LD_BASE`, `BRK_LIMIT`, `STACK_TOP`,
`HIGH_*`, `build_low_pml4`), `user/user.ld`, `user/validate.sh`;
`make test` (native programs), `make test-linux`, `make test-threads`,
`make test-nativeabi`, `make test-native-linux`.

## VFS, initrd and mounts

`kernel/src/vfs.rs` is a namespace over memfs/initrd nodes and mounted
filesystems. The node cache **grows**: `NODE_CAPACITY_INITIAL = 1024`, doubling
on demand up to `MAX_NODES = 262,144`; node indices and tree links are `u32`,
so a 1024-entry ceiling no longer caps the tree. Each node has a 256-byte name
buffer (255 usable bytes plus NUL, matching FFS2), mode/uid/gid, timestamps,
link count, mount index and filesystem object id;
paths are capped at 512 bytes. Nodes with
`mount_id == 0` are heap/initrd; mounted nodes carry `(mount_id, file_id)` so
inode numbers cannot collide across filesystems.

The mount table has `MAX_MOUNTS = 8` and four kinds: `Mem` (memfs), `Fat32`,
`FerrumFs2` and `Devtmpfs`. `vfs::init` parses the initrd, creates `/tmp`
(mode `01777`), populates the synthetic `/dev` devtmpfs, and creates
`/etc/motd` if absent.

`diskfs::init` calls `vfs::mount_boot`, which probes the block layer and
auto-mounts type-`0x99` FerrumFS2 read-write at `/disk` and type-`0xEF` FAT32
read-only at `/esp`. `mount`/`umount` and the mount table are exposed to the
shell and both syscall tables; a filesystem cannot be walked above its root.

The initrd is compiled in with `include_bytes!` as a FINITRD2/LZ4 container.
The decoded v1 archive is a 24-byte `FERRINIT` header (version 1, count
<= 128) plus 88-byte entries (64-byte NUL-padded absolute path, data offset,
size, mode 0=file/1=dir) with 8-byte-aligned data. The kernel caps the decoded
archive at 16 MiB, validates the header, count, table bounds and every entry
range, and points file data into kernel memory: initrd nodes are read-only and
zero-copy until a write allocates a heap buffer. `tools/mkinitrd.py` is
deterministic (sorted names, no timestamps) and has a self-test;
`tests/initrd/verify.py` decodes and fuzzes the container host-side.

FFS2 persists mode/uid/gid and POSIX ACL xattrs; FAT32 and memfs/initrd fall
back to mode bits. Credentials and ACL enforcement are in
[SECURITY.md](SECURITY.md); on-disk formats, snapshots, FAT32 and 4Kn are in
[FILESYSTEM.md](FILESYSTEM.md). The VFS page cache is bounded at 8192 data
pages (32 MiB) with 16384 hash slots and an LRU; see [MEMORY.md](MEMORY.md).

Evidence: `kernel/src/vfs.rs` (`MAX_NODES`, `NAME_MAX`, `PATH_MAX`, `init`,
`mount_boot`, initrd validation), `kernel/src/mount.rs` (`MAX_MOUNTS`,
`FsKind`), `kernel/src/initrd.rs`, `tools/mkinitrd.py`,
`tests/initrd/verify.py`; `make test`, `make test-fs`, `make test-ffs2`,
`make test-ffs2-rw`, `make test-largefile`.

## Loadable kernel modules

`kernel/src/module.rs` implements a bounded ELF64 `ET_REL` loader for
root-loaded modules.  Images are limited to 1 MiB and come from a boot-allocated
16 MiB physically contiguous arena below 1 GiB.  The arena's 2 MiB identity
leaves are split once at boot and shared with every Linux PML4, so section
permissions are real in the active address space: executable sections are
supervisor RX, read-only allocated sections are R+NX, and `.data`/`.bss` are
RW+NX.  Undefined symbols resolve only through a deliberate export table
(serial log, kernel heap, uptime, parameter lookup, character-device
registration, freestanding `mem*`).  Relocations are limited to
`NONE/64/PC32/PLT32/32/32S/PC64`.

A module must define `fmod_init`/`fmod_exit` and carry `.modinfo` with a unique
`name=` and the live `vermagic=` release (`6.1.0-ferrum`).  Up to eight modules
are tracked; each registered `/dev` device pins the module refcount while open.
`init_module`/`finit_module` load, `delete_module` unloads (refusing busy
modules), and `/proc/modules` plus `/sys/module/<name>/{refcnt,size,initstate,
parameters/*}` report live state.  `create_module`, `get_kernel_syms` and
`query_module` remain `ENOSYS`, matching x86_64 Linux's `sys_ni_syscall`.
There is no signature check, GPL-only export split, symbol versioning, forced
`O_TRUNC` unload or compressed-module support.  `make test-modules` loads a real
`/dev/fmodtest` fixture, exercises it, unloads it, and rejects a module with an
unknown export.  See `docs/LINUX_ABI.md` §12.2.

## Drivers

Drivers are kernel modules under `kernel/src/`; they register with the block
layer, VFS devtmpfs, network stack or input layer. MMIO BARs above the low
identity window live at `0xFFFF_C000_0000_0000` upward, one PML4 slot per
512 GiB.


| Subsystem | Files | Coverage | Gate / limits |
|-----------|-------|----------|---------------|
| Block | `ata.rs`, `ahci.rs`, `nvme.rs` | ATA bus-master DMA/PIO (LBA28/48), AHCI port DMA, NVMe single queue + namespace 1 with MSI-X/MSI or polled fallback | `make test-fs`, `tests/nvme`, `make test-irq`; all polled except the NVMe completion vector |
| virtio-blk/net | `virtio.rs`, `virtio_blk.rs`, `virtio_net.rs` | modern virtio 1.0 PCI transport | `make test-virtio` |
| USB | `usb.rs`, `usb_hid.rs` | xHCI root ports and USB 2.0 hubs, boot HID, BOT storage | `make test-usb`, `test-usb-hub`, `test-usb-storage`; PIT-polled |
| Network | `e1000.rs`, `virtio_net.rs`, `net.rs` | IPv4 (incl. bounded UDP/ICMP fragmentation/reassembly), ARP/ICMP/UDP/TCP/DNS/DHCP, IPv6 loopback/link-local/NDP/SLAAC with a bounded external slirp path, sockets | `make test-net`, `test-ipv6`, `test-ipv4-frag` |
| Audio | `hda.rs`, `alsa.rs` | Intel HDA playback + sink-monitor capture, CORB/RIRB, 16-entry BDL, `/dev/audio`, ALSA `/dev/snd`, PulseAudio native server | `make test-audio`, `make test-audio-alsa`, `make test-audio-session`, `make test-pulse`; no ADC/mic, mmap PCM or physical-hardware validation |
| Graphics | `drm.rs`, `virtio.rs` | virtio-gpu KMS/GEM/PRIME subset, framebuffer console | `make test-drm`; see [GRAPHICS.md](GRAPHICS.md) |
| Input | `keyboard.rs`, `mouse.rs`, `usb_hid.rs`, `virtio_input.rs`, `evdev.rs` | PS/2 and USB HID, structured input events, evdev | `make test-usb`, browser/GUI tests |
| Legacy timers | `pit.rs`, `pic.rs`, `rtc.rs` | 1000 Hz PIT, 8259 remap, CMOS clock | `make test` |
| ACPI/IRQ | `acpi.rs`, `apic.rs`, `ioapic.rs`, `msi.rs` | RSDP/MADT/FADT/DSDT, xAPIC, IOAPIC ISA routing, 32 MSI vectors | `make test-irq`; see [IRQ.md](IRQ.md) |

The xHCI path supports boot keyboards, boot mice, absolute HID tablets,
USB 2.0 hubs (single-TT alt 0 for multi-TT) and Bulk-Only Transport storage.
There is no EHCI/UHCI, SuperSpeed hub support, UAS, isochronous transfer,
multiple LUNs, or USB 4Kn. Network is polled; e1000 and virtio-net share the
same IPv4/IPv6 stack. The in-tree browser, TLS and
desktop consume these interfaces; driver-specific limits are in
[DRIVERS.md](DRIVERS.md), [NETWORKING.md](NETWORKING.md) and
[GRAPHICS.md](GRAPHICS.md).

Evidence: files listed in the table; `Makefile` targets `test-fs`,
`test-irq`, `test-net`, `test-usb`, `test-usb-storage`, `test-usb-hub`,
`test-audio`, `test-drm`, `test-virtio`.

## Console and serial

`kernel/src/console.rs` is one text console with two backends:

- **linear framebuffer** when `fb_present != 0`, `bpp == 32`, geometry is
  sane, the framebuffer does not overlap usable RAM and the range is below
  52-bit physical. It computes `cols = width / 8`, `rows = height / 16`, draws
  the built-in 8x16 font through the BootInfo channel masks, and caches a grid
  up to 256x96 cells. A framebuffer above the 64 GiB identity map is mapped
  with 4 KiB `PCD | NX` pages, capped at 65,536 pages.
- **VGA text** otherwise: 80x25 at `0xB8000` with the hardware cursor.

The ANSI parser implements SGR 0/1/22/30-37/39/40-47/49 and bright
90-97/100-107, cursor position/movement, `J`/`K` erase, CR/LF/tab/backspace,
and swallows OSC. Scrolling is a row-wise move plus fill. `CONSOLE_LOCK`
serialises output with interrupts disabled; before console init, `_print`
falls back to serial.

Every ground-state printable byte, CR, LF, tab and backspace is mirrored to
COM1 (115200 8N1, polled TX), which is how the test harness observes the
screen; a 16 KiB `dmesg` ring keeps printable history. The console is a text
console, not a terminal emulator or compositor.

Evidence: `kernel/src/console.rs` (`VGA_*`, `LOG_SIZE`, `init_fb`,
`mirror_serial`), `kernel/src/serial.rs`, `kernel/src/font.rs`; `make test`
(serial assertions in `tests/cases.txt`), `make screenshot`, `make test-browser`.

## ACPI

`kernel/src/acpi.rs` is small:

- validates the RSDP (both checksums), prefers the XSDT on revision >= 2, and
  falls back to the RSDT if a corrupt XSDT hides a valid one; every table
  header is bounds-checked and checksummed (16 MiB table cap, 1 MiB root cap);
- parses MADT types 0 (local APIC), 9 (x2APIC), 1 (IOAPIC), 2 (interrupt
  source override) and 5 (LAPIC address override). A LAPIC base override is
  accepted only when page-aligned, inside the identity map and not inside
  usable RAM; otherwise `0xFEE00000` is retained;
- parses FADT PM1a/PM1b ports and lengths, DSDT/`X_DSDT`, and reset GAS when
  it is I/O space below 64 KiB;
- scans DSDT for `_S5_` and decodes `SLP_TYPA`/`SLP_TYPB`. This is a pattern
  scan, not an AML interpreter; an unusual encoding yields the default 5/5.

`poweroff()` writes `(SLP_TYP << 10) | (1 << 13)` to PM1a and PM1b when
present, then falls back to the QEMU/Bochs ports `0x604` and `0xB004`, then
halts with a message. `reboot()` writes the FADT reset register when it is I/O
space, then tries `0xCF9`, the keyboard controller (`0xFE`), and finally a
null-IDT `int3` triple fault.

The MADT feeds [SMP.md](SMP.md); IOAPIC/MSI routing feeds [IRQ.md](IRQ.md).
There is no AML interpreter, S3/S4 sleep, CPU hotplug, SRAT/SLIT/NUMA
awareness, x2APIC register mode, or IOMMU interrupt remapping.

Evidence: `kernel/src/acpi.rs` (`valid_rsdp`, `find_table`, `parse_madt`,
`parse_s5`, `init`, `poweroff`, `reboot`); `make test` (every suite ends with
`shutdown`), `make test-irq`, `make test-smp`.

## Kernel state ownership

Two ownership rules divide the kernel's mutable state.  They are enforced by
types, not by convention:

1. **A lock either owns its data or it does not.**  `sync::IrqLock<T>` owns
   `T` in an `UnsafeCell`; the only way to reach `T` is the guard returned by
   `lock()`/`try_lock()`, whose lifetime borrows the lock.  A module that uses
   it needs no `static mut` and can be marked `#![deny(unsafe_code)]`
   (`locks.rs`, `clipboard.rs`, `fscontext.rs`, `mountapi.rs` are).
   `sync::IrqSpinLock` remains the data-less form for the large hot tables
   whose conversion is still outstanding; every remaining use is listed in
   §"Hard invariants" of `REPORT.md` §10.
2. **A reference to a heap description is an owned value.**  `fdtable::
   OpenFileRef` is a non-`Copy` handle that releases exactly one reference in
   `Drop`; `fdtable::FdHandle` adds the descriptor generation so a handle
   captured before `close`/`dup2` resolves to `EBADF` instead of the slot's
   next occupant.  `OpenFileRef::as_ptr()` is the raw boundary for code that
   has not been converted; it carries no release obligation.

Descriptors and tasks are the two objects whose *slot numbers* are reused, so
both have a generation check: a descriptor slot stores the description's
generation (`FdEntry::gen`), and a task slot stores the thread group's
generation (`Task::group_gen`).  `sched::TaskHandle` is the task-side value;
`sched::resolve` returns `None` after reap or slot reuse even though
`sched::task_mut(slot)` still returns the new occupant.

## Safety and security posture

The kernel enforces the following boundaries:

| Area | Status | Evidence and limits |
|------|--------|---------------------|
| Privilege separation | Implemented | ring 3, private PML4 per process, kernel pages `U/S = 0`; no KPTI |
| SMEP/SMAP/NX/WP | Implemented when CPU supports | CR4 bits set by `vmm::init`; kernel direct map is RWX, Linux PML4 has finer supervisor permissions |
| User copies / loaders | Implemented | page-table walks, range and permission checks, size caps; ELF/initrd bounds and CRC32C |
| Interrupt-safe locking | Implemented | `IrqSpinLock` (data-less) and `IrqLock<T>` (owns its data) both disable interrupts while held and restore `RFLAGS.IF` in the guard's `Drop`; the scheduler lock follows the same rule |
| DAC and capabilities | Bounded | uid/gid families, 16 supplementary groups, umask, mode bits, sticky directories, FFS2 POSIX ACLs; Linux ABI models five capability sets (`capget`/`capset`, ambient) but there are no file capabilities or user namespaces and classic DAC checks still use `euid == 0`; no LSM labels, filesystem quotas or login/PAM |
| Seccomp | Bounded | strict and classic-BPF filter modes, TSYNC install path; `SECCOMP_RET_USER_NOTIF` returns `ENOSYS` |
| BPF | Bounded | array/hash maps, acyclic-CFG verifier, `SOCKET_FILTER` interpreter, `PROG_TEST_RUN`, UDP `SO_ATTACH_BPF`; no JIT/BTF/map-in-map/per-CPU/tracing/cgroup attach |
| W^X for native user images | Implemented | `user.ld` R+X/R+W segments, `validate.sh` rejects W+X |
| SMP isolation | Bounded | ring-3 and the shell are BSP-pinned; kernel threads may run on APs |
| ASLR / stack canaries | Bounded (Linux) / none (native) | Linux ASLR M1 randomizes stack/mmap/PIE/ld.so; static ET_EXEC and native images fixed; no canaries/KASLR |
| Physical-hardware hardening | Not verified | QEMU TCG only; no IOMMU or firmware-hardening claim |

Important honest limits:

* **No KPTI** — the kernel and user share page tables, so Meltdown-class
  attacks against this kernel are not mitigated (SMEP/SMAP/NX do not help
  there). This is a deliberate simplicity trade-off.
* **Bounded Linux ASLR M1 only** — Linux execs randomize the stack base, the
  high-mmap cursor, PIE/ET_DYN load bias and the ld.so base (honoring
  `ADDR_NO_RANDOMIZE`); native static images stay at their fixed base and
  there is no kernel-stack/vDSO randomization or full `mmap_rnd_bits` parity.
  No stack canaries in either kernel or userland.
* **W^X for user images**: `user/user.ld` emits a page-aligned R+X text/rodata
  segment and an RW data/BSS segment; `validate.sh` rejects a W+X image. The
  kernel's own identity map is RWX; W^X covers native user images and the
  Linux PML4's supervisor view, not the kernel direct map.
* **No hardened allocator**: the slab validates magic and alignment and guards
  double frees, but it is not a security boundary. The PMM frame database
  tracks shared/COW/cache references, but it is not a page refcount: a stray
  free of a live page is still a kernel bug.
* **Credentials and capabilities are bounded**: classic DAC uid/gid
  credentials, 16 supplementary groups, umask, VFS R/W/X checks, sticky
  directories, xattrs and FFS2 POSIX ACL storage/inheritance work, and the
  Linux ABI models five capability sets with `capget`/`capset` and ambient
  capabilities. There are no file capabilities, securebits, user namespaces,
  LSM/audit labels, filesystem quotas or login/PAM/shadow, and privileged
  kernel checks still use `euid == 0` rather than a capability.
* **Seccomp is bounded**: strict mode, classic-BPF filters, per-task filter
  chains and `TSYNC` exist; user notification (`SECCOMP_RET_USER_NOTIF` is
  `ENOSYS`), an audit log, ptrace tracing and speculative-store filtering are
  absent.
* **eBPF is a bounded subset**: `bpf(2)` has array/hash maps and one
  interpreted program type (`SOCKET_FILTER`) with verifier-checked pointer,
  stack, map-value and helper use, plus a UDP attach path.  There is no JIT,
  BTF, map-in-map, per-CPU map, tracing/cgroup/XDP program or tail-call
  support, and the verifier rejects loops instead of doing bounded-loop
  analysis.
* **No rate limiting** on syscalls or console output.
* **Driver/VFS state is not audited for concurrent ring-3 execution on APs**:
  ring-3, the shell and Linux tasks run on the BSP; only kernel threads use
  APs. ACPI is a bounded parser, not an interpreter.
* The kernel is **not generally SMP-safe** outside the scheduler core.  The
  run queue, per-CPU current/idle state, APIC timer/IPIs and kernel-thread
  migration are SMP-aware, but ring-3 stays pinned to the BSP because VFS,
  console, drivers and parts of the syscall surface still assume serialised
  access.

Evidence: `kernel/src/vmm.rs`, `user.rs`, `idt.rs`, `sync.rs`, `cred.rs`,
`vfs.rs`, `linux.rs` (seccomp, credentials), `user/user.ld`,
`user/validate.sh`; `make test-security`, `make test`, `make test-linux`.

## Hard invariants

The rest of the kernel relies on these assumptions.

1. **`phys_to_virt(pa) == pa` up to the 64 GiB ceiling.** The PMM, page-table
   walker, ELF loader and user-copy code dereference physical addresses.
2. **The kernel PML4 is static and page-aligned.** Native address spaces copy
   all 512 entries at creation; later kernel changes do not reach existing
   native PML4s. Linux PML4s are fresh and share only selected entries.
3. **Every user VA is in `USER_BASE..USER_LIMIT` or the framebuffer window.**
   `copy_to_user`/`read_user` and the ELF loader enforce it.
4. **Init order is load-bearing:** VMM before PMM, PMM before `init_high`,
   frame DB before heap, GDT before SYSCALL MSRs, VFS before the shell,
   `smp::init` before `sched::init`, `release_aps` after idle tasks exist.
5. **A task's kernel stack top is in that CPU's `TSS.rsp0` before it runs.**
   Only the BSP updates the Linux syscall stack global.
6. **Low 1 MiB, the kernel `0x01000000..0x05000000` window, `4..16 MiB`,
   `BootInfo`, the memory map, the framebuffer and PMM metadata are never
   handed out by the PMM.**
7. **A page is allocated exactly once.** Shared/COW pages use the frame
   database and PTE software bits (`SHARED`, `COW`, `REF`, `CACHE`); freeing a
   mapped page or mapping it twice is a delayed bug.
8. **The initrd is read-only kernel memory.** `vfs::write_node` copies before
   writing; the original bytes belong to the kernel image.
9. **The user ABI is append-only.** Syscall numbers, struct layouts and the
   `BootInfo`/`MemMapEntry`/initrd layouts change only with a version bump.
10. **The console mirrors ground-state text to COM1.** Scheduler lock order is
    `IRQs off -> SCHED_LOCK -> PMM/VMM/heap`, and nothing sleeps under it.
11. **Ring-3 tasks stay on CPU 0.** `pinned_cpu = 0` covers native and Linux
    user tasks and the shell; `sched_setaffinity` accepts a self-mask but does
    not migrate, and `getaffinity` reports CPU 0.
12. **Kernel image plus boot stack stays below 16 MiB + 64 MiB**, as asserted
    by the linker and assumed by both loaders and the PMM reservation.

Evidence: `kernel/linker.ld`, `kernel/src/vmm.rs`, `kernel/src/pmm.rs`,
`kernel/src/sched.rs`, `kernel/src/user.rs`, `kernel/src/vfs.rs`,
`kernel/src/bootinfo.rs`, `kernel/src/initrd.rs`; `make verify`,
`make test-pmm`, `make test-smp`.

## Verification

`make test` covers boot, shell, VFS basics and the console mirror on BIOS and
UEFI; `make verify` checks image layout. `make test-pmm`, `make test-smp`,
`make test-irq`, `make test-fs`, `make test-ffs2`, `make test-ffs2-rw`,
`make test-linux`, `make test-threads`, `make test-usb*`, `make test-audio`,
`make test-drm`, `make test-net*`, `make test-browser` and `make test-desktop`
cover the subsystems named above. A test that is not run is not evidence;
fixture prerequisites are in [BUILDING.md](BUILDING.md), [COMPAT.md](COMPAT.md).
