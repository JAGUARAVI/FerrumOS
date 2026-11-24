# FerrumOS architecture

This document describes what the code in this tree actually does. Where the
implementation is incomplete, it says so. Numbers (sizes, addresses, counts)
are taken from the source and should be treated as the current contract.

- [Boot flow](#boot-flow)
- [Boot handoff ABI](#boot-handoff-abi)
- [Kernel entry and init order](#kernel-entry-and-init-order)
- [Virtual memory](#virtual-memory)
- [Physical memory](#physical-memory)
- [Kernel heap](#kernel-heap)
- [CPU tables, interrupts, time](#cpu-tables-interrupts-time)
- [Scheduler and tasks](#scheduler-and-tasks)
- [System calls](#system-calls)
- [User address spaces and ELF loading](#user-address-spaces-and-elf-loading)
- [VFS and initrd](#vfs-and-initrd)
- [Pipes and file descriptors](#pipes-and-file-descriptors)
- [Drivers](#drivers)
- [Console](#console)
- [Graphical desktop](#graphical-desktop)
- [ACPI](#acpi)
- [Safety and security posture](#safety-and-security-posture)
- [Invariants worth preserving](#invariants-worth-preserving)

---

## Boot flow

Two independent loaders produce the same handoff. They share the ABI in
[BOOT_ABI.md](BOOT_ABI.md); neither depends on the other.

### BIOS path

```
LBA 0            stage1.S   512 bytes, MBR partition table, 0x55AA
LBA 1 .. 64      stage2.S   32 KiB window, runs at physical 0x8000
LBA 128 ..       kernel     flat binary, loaded to 0x1000000 (16 MiB)
LBA 4096 ..      FAT32 ESP  type 0xEF, placed after the kernel by fix_layout
```

1. **stage1** (16-bit real mode, loaded by the firmware at `0x7C00`) requires
   INT 13h extensions, reads 64 sectors from LBA 1 to `0x0000:0x8000` via a
   disk address packet, and jumps there. The MBR also carries one partition
   entry for the ESP so the same image is mountable.
2. **stage2** sets up a COM1 diagnostic console, enables A20, collects the
   E820 map into `0x6800`, reads its kernel header (patched by
   `tools/mkdisk.py` at file offset `0x1F00`, i.e. linear `0x9F00`), and copies
   the kernel to `0x100000` in protected mode, one chunk at a time. It then
   tries VBE for a 32-bpp linear framebuffer (falling back to VGA text),
   scans for the ACPI RSDP in the EBDA and the top of low memory, builds
   identity page tables covering `0..4 GiB` with 2 MiB pages, enables PAE and
   long mode, and jumps to `0x100000` with `RDI` pointing at the `BootInfo` at
   `0x6000`.
3. The kernel replaces those page tables with its own 8 GiB map as its first
   memory action (see below), so the loader's 4 GiB map only has to survive
   until `vmm::init`.

### UEFI path

`boot/uefi/BOOTX64.EFI` is a freestanding PE32+ application (clang +
lld-link, no EDK2, no gnu-efi). It:

1. opens the volume it was loaded from and reads `\kernel.bin`;
2. claims a fixed set of physical pages for `BootInfo` (`0x7000`), the memory
   map (`0x8000`), the trampoline (`0x30000`), page tables (`0x40000`) and a
   trampoline stack (`0x8F000`);
3. builds a 4 GiB identity map with 2 MiB pages, extending it only if the GOP
   framebuffer lives above 4 GiB;
4. locates GOP and picks an RGBX/BGRX or BitMask 32-bpp mode, falling back to
   1024x768 / 1280x800 / 800x600;
5. finds the ACPI 2.0 (or 1.0) RSDP in the configuration table;
6. converts the UEFI memory map to the ABI's 24-byte entries, coalescing
   adjacent same-type ranges;
7. calls `ExitBootServices` inside a silent, allocation-free critical section
   (EDK2 changes the map key on every call), retrying on a stale key;
8. runs a 49-byte position-independent trampoline that clears interrupts,
   points `CR3` at `0x40000`, and jumps to `0x100000` with `RDI = 0x7000`.

`boot/uefi/README.md` documents the firmware quirks (the ACPI NVS hole at
`0x800000` under OVMF/q35, 48-byte descriptors, `-nodefaults` hiding the VGA
device) and the self-checking probe kernel that verifies the handoff.

---

## Boot handoff ABI

`BootInfo` is 128 bytes, `repr(C)`, magic `0x534F4D5552524546` ("FERRUMOS"
little-endian). The full field table is in [BOOT_ABI.md](BOOT_ABI.md); the
kernel's copy is `kernel/src/bootinfo.rs`. In summary it carries:

* `boot_type` (1 BIOS, 2 UEFI) and `version`;
* kernel physical base/size (`0x1000000` / 64 MiB reservation);
* a physical pointer to `MemMapEntry[]` with count and stride;
* framebuffer address, geometry, pitch, bpp, channel masks and a `present`
  flag (0 means "use VGA text at `0xB8000`");
* the physical RSDP, or 0;
* a `tsc_hz` field the loaders leave zero; the kernel calibrates.

`BootInfo::validate()` rejects a bad magic, a version other than 1, a stride
that is not `size_of::<MemMapEntry>()`, a count outside `1..=256`, a null map
pointer, and a kernel placement other than `0x1000000` with a size below 1 MiB.

The memory map types are `1` usable, `2` reserved, `3` ACPI reclaim, `4` ACPI
NVS, `5` bad. The UEFI loader maps `EfiConventionalMemory` to 1, ACPI reclaim
to 3, ACPI NVS to 4, and everything else to 2 — including loader and boot
services memory, which the kernel never reclaims.

---

## Kernel entry and init order

`kernel/src/entry.s` runs with paging already on:

1. `cli`, `cld`, stash `RDI` (BootInfo) in `r15`;
2. clear `CR0.EM`/`CR0.TS`, set `CR0.MP`; set `CR4.OSFXSR | OSXMMEXCPT`;
   `fninit`; load a sane `MXCSR` (`0x1F80`);
3. zero `.bss` (this covers the static page tables, scheduler tables, PMM
   bitmap and every `static mut`);
4. set `RSP` to `__stack_top` (the linker reserves a 512 KiB boot stack right
   after `.bss`) and call `kernel_main(bi)`.

`kernel_main` then runs subsystem init in a deliberate order, mirroring what
each step needs:

| Step | Module | Why here |
|------|--------|----------|
| 1 | `serial` | earliest output, no dependencies |
| 2 | `vmm::init` | installs the 8 GiB identity map; everything after can use physical addresses as pointers |
| 3 | `pmm::init` | needs the 8 GiB map to scan/free pages |
| 4 | `console::init` | needs the framebuffer address; may map it if above 8 GiB |
| 5 | `heap::init` + `heap::stress(32)` | slab caches over PMM pages; a boot-time sanity check |
| 6 | `gdt`, `idt` | TSS, kernel/user segments, exception gates |
| 7 | `pic`, `pit`, `keyboard`, `serial_input`, `mouse` | IRQ hardware; PIC is remapped before handlers are unmasked |
| 8 | `cpu::sti` then `pit::calibrate_tsc` | TSC calibration needs interrupts for PIT ticks |
| 9 | `vfs::init` | parses the embedded initrd |
| 10 | `acpi::init` | MADT CPU count, FADT, S5 type, reset register |
| 11 | `sched::init` | creates idle + `ksh`; starts preemption |
| 12 | `sched::start` | never returns |

Kernel-side boot time is printed as `boot complete in N ms` and is measured
with the PIT; on this machine it is about **50 ms**, most of which is the TSC
calibration window (a fixed 50 ms sleep) rather than real work.

---

## Virtual memory

`kernel/src/vmm.rs`. The kernel runs on its own `PML4` (a static, page-aligned
`PageTable`) and keeps a **full identity map of physical memory up to 8 GiB**.
That choice is the backbone of the design: `phys_to_virt(pa) == pa`, so the
kernel can dereference any physical page it owns, walk any page table, and
copy into a user page without a temporary mapping or a `memcpy` window.

### PML4 layout

| Entry | Covers | Contents |
|-------|--------|----------|
| `PML4[0]` | `0x0000_0000_0000_0000` – `0x0000_000F_FFFF_FFFF` | identity map: `PDPT` → 8 × `PD` → 512 × 2 MiB huge pages = 8 GiB |
| `PML4[2]` | `0x0000_0100_0000_0000` … | user image/heap/mmap (`USER_BASE`), per-process |
| `PML4[4]` | `0x0000_0200_0000_0000` … | user framebuffer mapping (`USER_FB_BASE`), per-process |
| `PML4[256]` | `0xFFFF_8000_0000_0000` … | kernel task stacks: `KSTACK_PDPT` → `KSTACK_PD` |

The identity map uses **2 MiB pages** (`HUGE`), `PRESENT|WRITE|GLOBAL`. There
is no separate direct-map window and no higher-half kernel text: the kernel
executes from its physical address. The high half exists only for stacks,
which keeps kernel stacks out of the identity map and gives each one a guard.

### Kernel stacks

`KSTACK_BASE = 0xFFFF_8000_0000_0000`, one slot per task, `KSTACK_SLOT = 64
KiB`, 128 slots (512 GiB of address space). `map_kstack(slot)` allocates 4 KiB
pages for pages `1..16` and leaves **page 0 unmapped as a guard page**. The
stack grows down from `base + 64 KiB`; overflow hits the guard and faults in
kernel mode, which is a panic rather than silent corruption.

### Privilege and protection bits

After building the map, `vmm::init`:

* sets `EFER.NXE` when CPUID reports NX, so the `NX` bit in entries takes
  effect;
* sets `CR4.PGE` (global pages), `CR4.SMEP`, and `CR4.SMAP` when available;
* sets `CR0.WP`, making read-only supervisor mappings actually read-only;
* loads `CR3` with `kernel_pml4_phys()` and marks the VMM ready.

### Page-table manipulation

`map_page` and `unmap_page` walk four levels and allocate intermediate tables
through a caller-supplied closure (`|| pmm::alloc_zeroed_page()`), so the same
code serves the kernel map, user maps and device mappings. They refuse to
split a `HUGE` entry; a 4 KiB request that lands inside a 2 MiB identity page
returns false. `walk`/`translate` are read-only traversals used by the ELF
loader and by the user-copy routines.

`flush_tlb()` reloads `CR3`; `flush_page(va)` is `invlpg`. There is no PCID
usage even when the CPU has it, so a CR3 switch flushes more than necessary.

---

## Physical memory

`kernel/src/pmm.rs`. An **order-based buddy allocator** with per-CPU
order-0 caches, backed by an exact allocation bitmap, one bit per 4 KiB page,
covering usable RAM up to a 64 GiB design ceiling (12 GiB tested).  The bitmap
and the per-page state/order metadata are placed below 8 GiB while the high
identity map is built, so their size depends on the machine rather than a
fixed `.bss` reservation.  Metadata is ~22 MiB at 64 GiB and ~356 KiB at
1 GiB; see [PMM.md](PMM.md).

Initialisation starts with every page marked used, then frees every page in
each `MEM_USABLE` range, then re-reserves:

* the first 1 MiB (BIOS data, EBDA, VGA, MBR, stage2, loader structures);
* the kernel window `kernel_phys .. kernel_phys + 64 MiB` — the whole reserved
  image+stack bound at 16 MiB, whether used or not;
* the `BootInfo` page and the memory-map pages;
* the framebuffer range (`pitch × height`) when `fb_present != 0`;
* physical `4..16 MiB`, the low virtual window reserved for Linux ELF images
  (see [LINUX_ABI.md](LINUX_ABI.md)). The kernel image and boot stack live at
  16 MiB and above; the linker asserts they stay below 16 MiB + 64 MiB;
* the PMM bitmap, per-page state bytes and per-order block bitmaps.

After reservations, every remaining free run is decomposed into naturally
aligned buddy blocks.  `alloc_page` pops from the current CPU's order-0 cache
and refills it from the buddy order bitmaps; `alloc_page_below/above` split a
block inside the requested window.  `alloc_contig(pages)` drains every cache
first (so cached pages can coalesce), allocates a power-of-two block and
returns the unused tail; it is capped at 65,536 pages (256 MiB), and
`alloc_contig_aligned` also allocates at least the requested alignment.
Freeing coalesces buddies in O(1) using the order bitmaps.

Consequences worth knowing:

* all usable RAM up to 64 GiB is managed (1 GiB identity pages above 8 GiB);
* with less than ~1 MiB of usable RAM the kernel cannot boot;
* the bitmap/state metadata size follows the managed range (12 GiB tested);
* there is no page refcount: freeing a page that is still mapped is a bug;
* `free_page` refuses reserved pages and reports double frees explicitly via
  `pmm::faults()`/`Stats`, but a double free is still a caller bug.

---

## Kernel heap

`kernel/src/heap.rs`, layered on the PMM.

* **Small objects** (≤ 2048 bytes) go to one of 8 slab caches:
  `16, 32, 64, 128, 256, 512, 1024, 2048` bytes. `cache_for(size)` picks the
  first cache that fits. Each slab is one 4 KiB page with a 32-byte header
  (`magic`, object size, capacity, free count, `next`, freelist) and a singly
  linked freelist threaded through the objects. The fast path is: current slab
  has a free object → pop the freelist head → decrement counters. That is why
  the measured round trip is around 10 ns.
* **Large objects** (> 2048 bytes) get physically contiguous pages via
  `alloc_contig`, with a 64-byte header (`magic "FERRLARG"`, size, page count,
  physical base) in front of the payload. A single allocation is capped at
  4096 pages.
* `kfree` decides which path it is on by inspecting the page containing the
  pointer (slab magic) and then the 64 bytes before the pointer (large magic).
  It validates alignment and refuses double frees by checking the slab's free
  count; a pointer into the middle of an object is silently ignored rather
  than corrupting the freelist.
* `krealloc` grows by allocate-copy-free; it never shrinks in place.
* One `IrqSpinLock` serialises the whole heap. With a single CPU and
  interrupts disabled inside the lock, this is sufficient; it is not an SMP
  allocator.

`heap::stress(rounds)` allocates a mixed set of 64 blocks per round, fills
them with a pattern, frees half, verifies the rest byte-for-byte, then frees
everything. It runs at boot (32 rounds) and again in `selftest`.

---

## CPU tables, interrupts, time

### GDT and TSS

`kernel/src/gdt.rs` builds 8 descriptors in a static array:

| Selector | Contents |
|----------|----------|
| `0x00` | null |
| `0x08` | kernel code, DPL 0, L=1 |
| `0x10` | kernel data, DPL 0 |
| `0x18` | user data, DPL 3 |
| `0x20` | user code, DPL 3, L=1 |
| `0x28` | TSS (16-byte system descriptor split over two slots) |

The TSS carries `rsp0`, which the scheduler rewrites on every context switch
(`gdt::set_kernel_stack(next.kernel_stack_top)`), and an I/O map base past the
end of the structure (no user I/O port access). `gdt_load` in assembly does
`lgdt`, a far return to reload `CS`, and reloads `DS/ES/FS/GS/SS`.

### IDT

`kernel/src/idt.rs` installs 256 gates from an assembly `isr_table`:

* vectors `0..47`: CPU exceptions (`0..31`) and remapped IRQs (`32..47`),
  interrupt gates, DPL 0 — except vector 3 (breakpoint) which is DPL 3;
* vector `0x80`: the syscall gate, DPL 3, so ring 3 can `int 0x80`;
* vector 255: a catch-all that panics.

The assembly stubs normalise the stack into a single `TrapFrame`
(`rax..r15`, `vector`, `error`, `rip`, `cs`, `rflags`, `rsp`, `ss`).
`interrupt_dispatch` routes by vector:

* `< 32` → `exception()`. A fault taken in user mode (`CS & 3 == 3`) prints
  `[user fault]`, the error code, `rip` and `CR2`, then `kill_current(0x80 |
  vector)`; a fault in kernel mode prints registers to both consoles and halts
  forever.
* `32..47` → `irq()`. Spurious IRQ7/IRQ15 are detected through the PIC ISR and
  dropped (with the master EOI a spurious slave IRQ still requires). Otherwise
  EOI then dispatch: IRQ0 → PIT, IRQ1 → keyboard, IRQ4 → serial RX, IRQ12 →
  mouse.
* `0x80` → `syscall::dispatch(frame)`.

`enable_irq`/`disable_irq` mask or unmask on the 8259 pair.

### PIC and timer

`pic::init` remaps the master to `0x20` and the slave to `0x28`, wires the
slave on IRQ2, starts fully masked, and clears pending state. Drivers unmask
what they use.

`pit::init` programs channel 0 in mode 2 with divisor `1193182 / 1000`, so
**IRQ0 fires at 1000 Hz**. Each tick increments a monotonic counter, polls the
UART (a belt-and-braces input path for firmware that leaves the 16550
interrupt latched), and calls `sched::on_tick(frame)`.

`pit::calibrate_tsc` reads the TSC, waits for 50 PIT ticks (`HZ / 20`), reads
it again, and derives `tsc_hz` from `delta_tsc * HZ / delta_ticks`. Benchmarks
convert cycles to nanoseconds with that value. The fixed 50 ms wait is the main
component of the reported boot time.

### RTC

`kernel/src/rtc.rs` reads CMOS registers 0x00–0x09 and 0x0B, waits out the
update-in-progress flag, converts BCD when the chip is in BCD mode, and
handles the 12-hour PM bit. `date` and the `time` syscall use it. It does not
handle century registers or time zones — it reports what the firmware RTC
says.

---

## Scheduler and tasks

`kernel/src/sched.rs`. Preemptive, priority-based, **SMP-aware**: one global
run queue, per-CPU current/idle/pending state and AP work stealing.  See
`docs/SMP.md` for AP bring-up and the lock protocol.

### Task structure

128 static `Task` slots (`MAX_TASKS`), each with:

* state byte: `UNUSED 0`, `READY 1`, `RUNNING 2`, `BLOCKED 3`, `SLEEPING 4`,
  `ZOMBIE 5`;
* `user` flag, `wait_kind` (`WAIT_NONE`/`WAIT_INPUT`), 8-bit priority,
  32-bit quantum and ticks left, cumulative `cpu_ticks`;
* saved `rsp` for the context switch, `kernel_stack_top`, `kstack_slot`;
* `pml4`, entry point, user stack pointer, `brk` start/current, `mmap_next`,
  exit code, `fb_mapped`;
* parent pid, 32-byte name;
* a shared, refcounted `fdtable` pointer (dynamic descriptor table);
* a 512-byte `fxsave` area (aligned 16);
* `pinned_cpu` (-1 = any CPU, otherwise a fixed slot), `on_cpu` (currently
  executing CPU, -1 = none) and `on_rq`.

Slots double as PIDs: the index is the pid, so a pid is stable until the task
is reaped. `alloc_slot` picks the first unused slot, which means PIDs are
reused after reaping — fine while there is no pid namespace or epoll-like
state.

### Ready queues

32 priority levels (`PRIO_LEVELS`), each a FIFO (`head`/`tail`, singly linked
through `Task.next`) **shared by every CPU**. A `u32` ready bitmap has one bit
per non-empty level. A CPU selects the lowest non-empty level, then walks that
list for the first `READY` task eligible for it (`pinned_cpu < 0` or equal to
the CPU). This is O(1) in the common case and O(tasks) only when a priority
contains pinned-away entries; ineligible priorities are masked in a local
copy rather than spun on.  `remove_from_queues` is O(tasks) and only runs on
kill/reap.

All queue and task-state mutations take `SCHED_LOCK`, a raw IRQ-disabled
spinlock.  Lock order: `IRQs off -> SCHED_LOCK -> PMM/VMM/heap/fdtable locks`.
The scheduler never sleeps while holding it.

Priorities in the tree: idle 31, shell 5, user programs 10, benchmark workers
10, kernel workers as created. `sleep_ms` **lowers** a sleeping task's
priority number by one each time it goes to sleep (aging), which gradually
raises long sleepers — a crude anti-starvation heuristic. There is no
priority inheritance.

### Context switch

`sched_switch(prev_rsp, next_rsp)` (assembly) pushes `rbx, rbp, r12–r15`,
stores `rsp` through `prev_rsp`, loads `rsp` from `next_rsp`, pops the same six
registers, and `ret`s into the resumed task with `RAX=0`.  Save and restore
are one asm block so no later call can clobber the saved return address (see
`docs/SMP.md`). `schedule()`:

1. disables interrupts (`save_and_disable`) and re-enables them on return;
2. if the previous task was `RUNNING`, marks it `READY`;
3. stores it in this CPU's **pending** slot and picks the next eligible task
   (this CPU's idle when none is eligible);
4. if it is the same task, stays on it (cheap no-op switch);
5. otherwise sets `RUNNING`, updates this CPU's `current`, writes `TSS.rsp0`,
   switches `CR3` when the `pml4` differs, restores `IA32_FS_BASE`,
   `fxsave`s/`fxrstor`s the FPU state, and calls `sched_switch`;
6. the incoming task (or `task_start_*`) calls `sched_publish_pending`, which
   clears the outgoing task's `on_cpu` and enqueues it if it is `READY`.  A
   task is never visible to another CPU before its registers are completely
   off the old stack.

New kernel threads get a hand-built stack whose return address is
`task_start_kernel` (publish, `sti`, `kthread_bootstrap`). New user tasks use
`task_start_user` or `task_start_user_regs` (full GPR image for fork/vfork);
both publish the pending task before `iretq` to ring 3.

### Preemption

`on_tick` runs from the BSP PIT or an AP local-APIC timer with interrupts
already off:

* wakes sleepers whose `wake_tick` has passed (only enqueueing tasks that are
  not still executing on a CPU; otherwise `sched_publish_pending` does it);
* increments this CPU's `ticks`/`task_ticks` and the current task's
  `cpu_ticks`;
* for a **user** task, decrements `ticks_left` and, at zero, sets this CPU's
  `need_resched` and switches immediately;
* for a **kernel** task, only sets `need_resched`; the switch happens at the
  next explicit `preempt_point()` (after a syscall) or blocking call. This
  avoids switching away from a kernel thread in the middle of arbitrary kernel
  code, at the cost of coarser kernel preemption.

Each CPU has a private idle task, never placed on the run queue.  After
returning from `schedule`, the idle loop re-checks the queue before `hlt`; an
enqueue also sends a reschedule IPI to idle CPUs.

### Blocking, sleeping, waiting

* `wait_input()` blocks the task (`BLOCKED`, `WAIT_INPUT`) and reschedules;
  `keyboard::push` wakes all input waiters, which then re-check the queue.
* `sleep_ms(ms)` sets `SLEEPING` with `wake_tick = ticks + ms` and reschedules
  in a loop until the deadline passes.
* `wait_pid(pid)` polls child state every 5 ms and returns the exit code.
* `task_exit(code)` drops the task's fd-table reference, marks it `ZOMBIE`,
  records the exit code and reschedules; the slot, address space and kernel
  stack are only freed by `reap`, which the shell and `wait` call. A task that
  is never reaped leaks its slot and pages.  `reap` refuses a task whose
  `on_cpu` is still set, unmaps its kernel stack under the scheduler lock,
  performs a TLB shootdown on the other CPUs (vector `0xF2`) and only then
  returns the pages to the PMM.  Linux address-space release and thread-group
  reaping are BSP-only.
* `kill(pid, code)` refuses the idle task and already-zombie tasks, removes
  the target from its queue and marks it `ZOMBIE`; if the target is the
  current task it reschedules from inside `kill_current`.

`kill` does not free anything, and does not interrupt a task blocked inside a
kernel syscall other than by making it runnable so it observes its state.

---

## System calls

The gate is `int 0x80`. Convention: `rax` = number, arguments in
`rdi, rsi, rdx, r10, r8, r9`, return in `rax` (negative errno on failure), all
other registers preserved. The authoritative table is in
[SYSCALL_ABI.md](SYSCALL_ABI.md) and `kernel/src/syscall.rs`; the live numbers
are `0..76` (66 retired) and cover process control (`exit`, `fork`-less
`spawn`, `spawn_ex`, in-place `exec`, `spawn_linux`, `wait`, `kill`, sessions,
process groups, signals and `wait_status`), I/O (`write`, `read`, `open`,
`close`, `pipe`, `poll`, `dup2`), filesystem (`readdir`, `stat`, `mkdir`,
`unlink`, `rename`, `write_file`, metadata and mount/umount), memory (`brk`,
`mmap`, `munmap`, `mmap_fd`), IPC (`socketpair`/AF_UNIX, `bind`/`listen`/
`accept`, `sendmsg`/`recvmsg` with `SCM_RIGHTS`, `memfd_create`), and
introspection (`uname`, `uptime`, `ticks`, `time`, `info`, `ps`, `random`,
`fb_info`, `fb_map`, `input`, `gui`, `shutdown`).

Dispatch is a single `match` in `syscall::dispatch`. Two properties matter:

1. **It refuses non-user callers.** If the trap frame's `CS` is not ring 3,
   the call returns `ENOSYS`. The syscall layer therefore assumes a valid,
   current user task for every call.
2. **Every pointer is validated against the current process's page tables.**
   `user::copy_to_user` and `user::read_user` range-check against
   `USER_BASE..USER_LIMIT`, walk the page tables, require `PRESENT|USER` (and
   `WRITE` for copies *to* user memory), then copy through the identity map.
   Lengths are bounded per call (write/read ≤ 1 MiB, paths < 128 bytes,
   `write_file` ≤ 4 KiB, `random` ≤ 4 KiB, paths and structs are fixed-size).
   A copy that crosses a hole fails with `EFAULT` rather than faulting the
   kernel.

User strings are **not** NUL-terminated: `open`, `spawn`, `stat`, `mkdir`,
`unlink`, `readdir` and `write_file` take an explicit length and reject an
embedded NUL. This avoids `strnlen` on user pointers entirely.

After dispatch, `sched::preempt_point()` runs, so a kernel-side need-resched
takes effect at syscall boundaries.

---

## User address spaces and ELF loading

`kernel/src/user.rs` and `kernel/src/elf.rs`.

### Layout

| Range | Size | Purpose |
|-------|------|---------|
| `USER_BASE = 0x0000_0100_0000_0000` | — | base (PML4 index 2) |
| `USER_BASE + 0x0040_0000` | up to 16 MiB | ELF image (`min_page..max_page`) |
| `USER_BASE + 0x0100_0000 - 0x1_0000` | 64 KiB | stack (16 pages), top at +16 MiB |
| one page below the stack | 4 KiB | unmapped guard |
| `USER_HEAP_LIMIT` | — | top of `brk`: stack bottom minus one page |
| `USER_MMAP_BASE = +0x0200_0000` | 24 MiB | `mmap` region |
| `USER_MMAP_LIMIT = +0x0380_0000` | — | `mmap` ceiling |
| `USER_LIMIT = USER_BASE + 64 MiB` | — | hard user VA limit |
| `USER_FB_BASE = 0x0000_0200_0000_0000` | framebuffer size | `fb_map` (PML4 index 4) |

`new_address_space()` allocates a zeroed PML4 and copies **all 512 kernel
PML4 entries** into it. User processes therefore share the kernel's identity
map and kernel stacks; isolation comes from `U/S` bits, not from separate
tables. This is why there is no KPTI and why a kernel pointer is never exposed
to user code.

`destroy_address_space()` walks only `PML4[2]` and `PML4[4]`, frees the leaf
pages under them, frees the intermediate tables and the PML4 itself. The
identity map is shared and must not be freed — the code is careful to free
only the two user trees, and the framebuffer tree frees tables but **not**
leaves (device memory).

### Loader

`elf::load` accepts only:

* ELF64, little-endian, version 1;
* `ET_EXEC`, `EM_X86_64`;
* 1..=32 program headers, `phentsize >= 56`;
* every `PT_LOAD` fully inside `USER_BASE + 0x1000 .. USER_LIMIT`;
* a total image span ≤ 16 MiB and ≤ 4096 pages.

It maps each page with `PRESENT|USER|NX`, adding `WRITE` for writable segments
and clearing `NX` for executable ones, then copies `p_filesz` bytes and zeroes
up to `p_memsz`. The entry point must lie inside the loaded span. `brk` starts
at the end of the image.

User images are **one `PT_LOAD`** at `USER_BASE + 4 MiB` (`user/user.ld`), so
the loader's multi-segment support is exercised but the shipped programs use
the simple case.

### Program start

`spawn(path, args, parent)`:

1. looks the path up in the VFS, refuses directories;
2. creates the address space and loads the ELF;
3. maps 64 KiB of stack below `USER_STACK_TOP`;
4. writes `argc`, `argv[]`, a NULL envp terminator and the argument strings
   onto the stack, 8-byte aligned;
5. creates the task with `argc`, `argv` and the entry point.

The process entry stub in `user/userlib.rs` (`_start`) reads `argc`/`argv`
from registers and the stack, calls `user_main`, then `exit`s with its return
value. Faults in ring 3 kill the task with an exit code of `0x80 | vector`;
the parent's `wait` returns it.

---

## VFS and initrd

`kernel/src/vfs.rs` is a fixed-size unified tree. At boot it parses the
embedded initrd and, after the ATA driver probes, attaches the persistent
type-0x99 FFS2 data partition at `/disk` (see
[FFS2_DEFAULT.md](FFS2_DEFAULT.md)).  The in-memory half is still
deliberately small:

* 1024 nodes (`MAX_NODES`), each with `used`, `is_dir`, `writable`, parent,
  first child, next sibling, a 64-byte name, a data pointer/size/capacity;
* one root node `/`; children are a singly linked list per directory;
* the **initrd** is compiled into the kernel
  (`include_bytes!("../build/initrd.img")`) and its file data points **into
  the kernel image** — read-only, zero-copy;
* writing to an initrd node allocates a heap buffer (power-of-two capacity,
  lazy copy-on-write) and flips `writable`, so `/etc/motd` can be edited
  without touching the original bytes;
* `/tmp` and `/dev` are created at init and are heap-backed; `/disk` is the
  mounted data filesystem and its nodes carry a mount index plus that
  filesystem's object id, so `read_at`/`write_node` dispatch through the
  mount table to FerrumFS2, FAT32 or a scratch block volume;
* `lookup`, `mkdir_p`, `create_file_p`, `unlink`, `rename_result`, `read_at`
  and `write_node` are the operations.  DAC mode/uid/gid, timestamps,
  hard links and symlinks are implemented on the persistent filesystems;
  memfs has no persisted metadata.  File sizes and offsets are `u64`.

The initrd format is in [INITRD_FORMAT.md](INITRD_FORMAT.md): a 24-byte header
(`"FERRINIT"`, version 1, entry count, reserved) followed by 88-byte entries
(64-byte path, absolute offset, size, mode 0=file/1=dir, reserved), with data
8-byte aligned. `tools/mkinitrd.py` builds it deterministically (sorted names,
no timestamps) and validates it with a self-test; the kernel re-validates the
magic, version, count, table bounds and every entry's data range at boot. The
kernel does not trust the archive: a malformed initrd fails `vfs::init` with a
message instead of indexing out of bounds.

---

## Pipes and file descriptors

`kernel/src/pipe.rs`: 16 pipes, each a 4 KiB ring buffer with reader/writer
counts. `write` appends what fits and returns the count; `read` returns
`Some(n)`, `Some(0)` at EOF (no writers), or `None` when it would block.
Closing both ends recycles the slot.

Each task has 8 fds:

* `0` console input, `1`/`2` console output — but if the task's fd 1 or 2 is
  a pipe writer (set by `spawn` with a stdout fd), writes go to the pipe;
* `3..7` are opened files or pipe ends (`FD_FILE`, `FD_PIPE_READ`,
  `FD_PIPE_WRITE`);
* file fds carry a node index and a byte offset.

`sys_spawn` lets a child inherit a pipe writer as its stdout/stderr, which is
how the shell captures or redirects a program's output. There is no `dup`,
`dup2` or `fork`; descriptors are set up at spawn time or created by `pipe`.

Because the writer blocks with `sleep_ms(1)` when the pipe is full and the
reader blocks with `sleep_ms(2)` when it is empty, pipes work but are polling
based; there are no wait queues per pipe.

---

## Drivers

| Driver | File | Notes |
|--------|------|-------|
| COM1 (16550) | `serial.rs` | polled TX, 115200 8N1; mirror of console text |
| Serial RX | `serial_input.rs` | IRQ4 handler plus a polled fallback called from the PIT |
| PS/2 keyboard | `keyboard.rs` | 8042, scancode set 1, shift/ctrl/alt/caps, arrows, extended scancodes, `^C`/`^L` |
| PS/2 mouse | `mouse.rs` | 8042 auxiliary port, 3-byte packets, IRQ12 |
| PIT | `pit.rs` | 1000 Hz tick, monotonic ms, TSC calibration |
| PIC | `pic.rs` | 8259 remap, mask/unmask, EOI, spurious IRQ detection |
| RTC | `rtc.rs` | CMOS BCD/binary, 12/24h |
| VGA text | `console.rs` | fallback when no linear framebuffer |
| Framebuffer | `console.rs` | 32-bpp, channel masks, 8x16 font, ANSI subset |
| ACPI | `acpi.rs` | RSDP/XSDT/FADT/MADT/DSDT, S5 poweroff, reset |
| ATA DMA/PIO | `ata.rs` | primary/secondary IDE, LBA28/LBA48 identify, bus-master READ/WRITE DMA with bounded PIO fallback; block layer scans MBR and GPT |
| PCI | `pci.rs` | config-space enumeration, BAR sizing, e1000 probe |
| e1000 | `e1000.rs` | poll-mode legacy descriptors, EEPROM MAC, link |
| IPv4/IPv6 | `net.rs` | ARP, ICMP, UDP, DNS A, TCP client/server, socket table; IPv6 `::1` ICMPv6/UDP/TCP with extension-header validation, no external IPv6 |
| Intel HDA | `hda.rs` | playback-only CORB/RIRB codec enumeration, 48 kHz S16LE stereo, 16-entry BDL, `/dev/audio`; no mic/mixer/hotplug |
| FerrumFS2 | `ffs2.rs`, `ffs2_rw/`, `mount.rs`, `diskfs.rs` | persistent FFS2 `/disk` (FAT32 also mounts) |

The xAPIC, IOAPIC and PCI MSI/MSI-X paths are in `apic.rs`, `ioapic.rs` and
`msi.rs` (see `docs/IRQ.md`); the PIT still enters through the legacy PIC and
no HPET driver exists.  USB/xHCI, PCI/ATA/e1000 are port- or MMIO-mapped and
polled where appropriate. The Linux ABI loader, private low PML4 and
`syscall` entry live in `kernel/src/linux.rs` with the ABI tables in
`kernel/src/linux_abi/`; see [LINUX_ABI.md](LINUX_ABI.md).

### Input model

`keyboard.rs` owns a 256-byte character queue (`push`, `try_pop`,
`read_char`) fed by:
* the keyboard IRQ (translated through a US scancode map),
* the serial IRQ (CR → LF, DEL → BS),
* the polled UART path in the PIT handler.

Separately, `input.rs` owns a 128-entry queue of structured `InputEvent`s
(key with code/scancode/pressed, or mouse with dx/dy/buttons), consumed by
`sched`'s `SYS_INPUT`. The shell uses characters; a GUI uses events.

---

## Console

`console.rs` is one object with two backends:

* **linear framebuffer** if `fb_present != 0`, `bpp == 32` and geometry is
  sane: it derives `cols = width / 8`, `rows = height / 16`, and draws each
  glyph from the built-in 8x16 font by writing 32-bit pixels through the
  BootInfo channel masks. If the framebuffer is above 8 GiB it maps it into
  the kernel PML4 with `PCD` (uncached) first.
* **VGA text** otherwise: 80x25 at `0xB8000` with the hardware cursor.

It implements a small ANSI/VT parser: `CSI m` (SGR 0/1/22/30–37/39/40–47/49,
plus bright 90–97/100–107), `H`/`f` cursor position, `A`/`B`/`C`/`D`, `J`
(clear screen / clear to end), `K` (clear line), `\r`, `\n`, `\t`, backspace,
and OSC swallowing. Scroll is a full-row `ptr::copy` of the framebuffer plus a
background fill.

Every ground-state byte is also mirrored to COM1, which is how the test
harness sees exactly what the screen shows. A 16 KiB ring buffer (`dmesg`)
keeps the printable history.

Output is serialised by `CONSOLE_LOCK` with interrupts disabled during writes.
`_print` falls back to serial-only before the console is initialised, so early
boot messages are never lost.

---

## Graphical desktop

`/bin/desktop` (`user/programs/desktop.rs` plus `user/gui/`) is an ordinary
ring-3 program, not a kernel feature. It starts from the shell's `gui` command
(aliases `desktop`, `startx`), which:

1. `spawn`s `/bin/desktop`,
2. calls `SYS_GUI(1)` so the shell knows the framebuffer is owned,
3. clears the character console and waits for the child,
4. on exit calls `SYS_GUI(0)` and restores the text console.

The program itself:

* maps the framebuffer with `SYS_FB_MAP` (`USER_FB_BASE`, 2 TiB) and renders
  in software into an `mmap`ed backbuffer — no kernel graphics calls;
* embeds the same 8x16 font used by the kernel console
  (`include!("../../kernel/src/font.rs")`, which is why the GPL notice applies
  to it too);
* owns four windows (terminal, files, monitor, about) plus a dock and a top
  bar with live RAM/CPU/clock from `SYS_INFO`, `SYS_PS` and `SYS_TIME`;
* receives input as structured events through `SYS_INPUT` (key press/release
  with scancode, mouse dx/dy/buttons) and implements its own hit testing,
  dragging, focus and z-order;
* spawns `/bin/hello` and captures its output through a pipe for the terminal;
* prints one machine-readable line, `[gui] WxH terminal@x,y,w,h dock@x,y,w`,
  to the serial console after the first frame so a harness can compute hit
  targets without guessing.

Because everything is user space, a bug in the desktop kills the desktop task
(the kernel prints `[user fault]` and the shell prints `desktop exited (N)`),
not the kernel. The desktop is covered by `make test-gui` /
`make test-gui-uefi`, which drive it with synthetic mouse and keyboard input
and assert on screenshots plus the serial mirror of the terminal scrollback.

---

## ACPI

`acpi.rs` is deliberately small:

* validates the RSDP (both checksums), prefers the XSDT on revision ≥ 2, else
  the RSDT;
* walks tables with the checksum check and a 16 MiB size cap;
* `MADT`: records every enabled local APIC/x2APIC entry, the LAPIC base, the
  IOAPIC entries and interrupt-source overrides.  The kernel also scans the
  EBDA/ROM for the RSDP when the BIOS loader passes `rsdp = 0`.  AP bring-up,
  per-CPU APIC timers and the scheduler are described in `docs/SMP.md`.
  IOAPIC ISA routing and one NVMe MSI-X vector are described in
  `docs/IRQ.md`; x2APIC register mode, IOMMU interrupt remapping and CPU
  hotplug remain absent;
* `FADT`: PM1a/PM1b control ports, PM1 control length, DSDT address (or the
  X_DSDT field), the reset register (GAS, only I/O space below 64 KiB);
* `DSDT`: scans AML for `_S5_` and decodes the two package integers that give
  `SLP_TYPA`/`SLP_TYPB`. This is a pattern scan, not an AML interpreter; a
  firmware that encodes `_S5` in an unusual way yields the default 5/5.

`poweroff()` writes `(SLP_TYP << 10) | (1 << 13)` to PM1a (and PM1b when
present), then falls back to the QEMU/Bochs ports `0x604` and `0xB004`, then
halts with a message. `reboot()` writes the FADT reset register if it is I/O
space, then tries `0xCF9`, the keyboard controller (`0xFE`), and finally a
null-IDT triple fault.

---

## Safety and security posture

What is actually enforced:

* **Privilege separation**: user code runs at CPL 3 with its own page tables
  copied from the kernel PML4; kernel pages have `U/S = 0`.
* **SMEP** blocks ring-0 execution of user pages; **SMAP** blocks implicit
  supervisor access to user pages; **NX** makes data pages non-executable
  (kernel stacks are mapped `NX`; user pages are `NX` unless the segment is
  executable); **CR0.WP** makes read-only supervisor pages read-only.
* **Explicit user copies** through page-table walks with range, presence and
  permission checks, plus per-call length caps. Kernel and user pointers are
  never confused.
* **Loader validation**: ELF headers, segment bounds, image size and entry
  point are all checked; the initrd is re-validated at boot.
* **Interrupt-safe locking**: `IrqSpinLock` disables interrupts while held, so
  a handler can never deadlock against a lock held in thread context on the
  same CPU.  The scheduler uses its own raw spinlock with the same invariant.
* **SMP scheduler core**: APs are started with INIT-SIPI-SIPI, have private
  GDT/TSS and per-CPU idle tasks, and run unpinned kernel threads from the
  global queue.  Ring-3/Linux tasks are pinned to the BSP; VFS, console,
  syscall and driver state are not generally SMP-safe.
* **Panic path** disables interrupts and prints to serial and screen before
  halting; a kernel fault never returns to user mode.

What is **not** there, and should not be implied:

* **No KPTI** — the kernel and user share page tables, so Meltdown-class
  attacks against this kernel are not mitigated (SMEP/SMAP/NX do not help
  there). This is a deliberate simplicity trade-off.
* **Bounded Linux ASLR M1 only** — Linux execs randomize the stack base, the
  high-mmap cursor, PIE/ET_DYN load bias and the ld.so base (honoring
  `ADDR_NO_RANDOMIZE`); native static images stay at their fixed base and
  there is no kernel-stack/vDSO randomization or full `mmap_rnd_bits` parity.
  No stack canaries in either kernel or userland.
* **W^X for user images**: `user/user.ld` emits a page-aligned R+X text/rodata
  segment and an RW data/BSS segment; `validate.sh` rejects a W+X image.
* **No hardened allocator**: the slab validates magic and alignment and guards
  double frees, but it is not a security boundary.
* **No capability model**: classic DAC uid/gid credentials, 16 groups, umask,
  VFS R/W/X checks, sticky directories and chmod/chown are implemented, but
  there are no capabilities, ACLs, xattrs, quotas, login/PAM/shadow or
  privilege separation beyond root vs. non-root.
* **Seccomp is strict-only**: `PR_SET_NO_NEW_PRIVS` and `SECCOMP_SET_MODE_STRICT`
  are enforced; filter BPF, TSYNC and user notification are absent.
* **No rate limiting** on syscalls or console output.
* The kernel is **not generally SMP-safe** outside the scheduler core.  The
  run queue, per-CPU current/idle state, APIC timer/IPIs and kernel-thread
  migration are SMP-aware, but ring-3 stays pinned to the BSP because VFS,
  console, drivers and parts of the syscall surface still assume serialised
  access.

This is a from-scratch OS with explicit limitations, not a claim of
production hardening or Linux parity.  The test evidence and current gaps are
tracked in [AGENT_LEDGER.md](AGENT_LEDGER.md) and [ROADMAP.md](ROADMAP.md).

---

## Invariants worth preserving

If you change the kernel, these are the assumptions the rest of it silently
relies on.

1. **`phys_to_virt(pa) == pa` for all `pa < 8 GiB`.** The PMM, page-table
   walker, ELF loader and user-copy code all dereference physical addresses
   directly. Breaking the identity map breaks everything.
2. **`kernel_pml4()` is a static, page-aligned table.** Every user PML4 is a
   copy of its 512 entries at `spawn` time; later kernel mapping changes are
   not propagated.
3. **Every user address is in `USER_BASE .. USER_LIMIT` or the framebuffer
   window.** `copy_to_user`/`read_user` reject anything else, and the ELF
   loader refuses segments outside it.
4. **The scheduler runs with interrupts disabled and on one CPU.** `CURRENT`,
   the ready queues and the bitmap are plain statics. `schedule()` must never
   be called from an IRQ while the interrupted context holds a lock that the
   next task will take.
5. **A task's kernel stack is `kernel_stack_top` and is installed in
   `TSS.rsp0` before it runs.** A context switch that forgets this will take
   the next interrupt on the wrong stack.
6. **Low 1 MiB, the 8 MiB kernel window, `BootInfo`, the memory map and the
   framebuffer are never handed out by the PMM.** Each is explicitly
   re-reserved in `pmm::init`.
7. **A page is allocated exactly once.** There are no refcounts; freeing a
   mapped page, or mapping a page twice, is a bug with delayed symptoms.
8. **The initrd is read-only kernel memory.** `vfs::write_node` must copy
   before it writes; the original bytes belong to the kernel image.
9. **The user ABI is append-only.** Syscall numbers, struct layouts and the
   `BootInfo`/`MemMapEntry`/initrd layouts are shared with userland and the
   loaders; changing a field means bumping a version.
10. **The console mirrors to COM1 in ground state.** The test harness depends
    on it for every assertion.
