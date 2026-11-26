# Symmetric multiprocessing

FerrumOS boots application processors (APs) from the ACPI MADT, gives each CPU
a private idle task, runs a local-APIC timer on APs (the BSP keeps the PIT),
and schedules unpinned kernel threads across the resulting CPUs. The policy
bound is **four APs plus the BSP** (five CPUs online) even when the firmware
describes more; the per-CPU arrays have 16 slots. Ring-3 native tasks, ring-3
Linux tasks and the kernel shell stay pinned to the BSP because the syscall,
VFS, console and driver layers are not audited for concurrent ring-3 execution
on APs.

QEMU TCG is the test machine; this workspace has no `/dev/kvm`. The
trampoline, INIT-SIPI-SIPI timing, A20 and APIC behaviour are QEMU-tested
only; no physical x86_64 machine has been validated.

See [ARCHITECTURE.md](ARCHITECTURE.md), [IRQ.md](IRQ.md) and
[MEMORY.md](MEMORY.md) for boot/scheduler, interrupt routing and PMM caches.

## Discovery

The BIOS loader scans the EBDA and the `0xe0000..0xfffff` ROM window in
16-byte steps and passes the RSDP in `BootInfo`; the UEFI loader takes it from
the configuration table. `acpi::init` validates the hint and rescans when it
is zero or malformed. The RSDP must carry a valid 20-byte checksum and, for
revision >= 2, a valid extended checksum and a bounded length. XSDT/RSDT
entries and every table header are bounds-checked and checksum-validated
before the MADT is used.

`acpi::parse_madt` records, in MADT order:

| MADT type | Meaning | Recorded fields |
|-----------|---------|-----------------|
| 0 | Processor Local APIC | 8-bit APIC ID, enabled flag |
| 9 | Local x2APIC | 32-bit APIC ID, enabled flag, x2APIC marker |
| 1 | IOAPIC | ID, MMIO address, GSI base |
| 2 | Interrupt Source Override | bus, source IRQ, GSI, polarity/trigger |
| 5 | Local APIC address override | 64-bit LAPIC base |

The BSP APIC ID comes from CPUID (`leaf 0x0b:EDX` when available, else
`leaf 1:EBX[31:24]`). The LAPIC base comes from `IA32_APIC_BASE`; if that
reads zero, the MADT value is used. A MADT LAPIC override is accepted only
when page-aligned, inside the identity-mapped range, and not inside usable RAM
(`pmm::overlaps_usable`); otherwise `0xFEE00000` is retained.

`acpi::print_topology()` emits the raw topology. QEMU `-smp 4` produces a line
of the form:

```text
smp: 4 CPUs, BSP id 0, LAPIC 0xfee00000
smp:   madt cpu0 apic id 0 enabled
...
smp:   madt ioapic0 id 0 addr 0xfec00000 gsi base 0
smp:   madt iso0 bus 0 irq 0 -> gsi 2 flags 0x0000 (active-high,edge)
```

Enabled MADT processor entries are the only candidates. The BSP is skipped;
duplicate APIC IDs, IDs that a forced xAPIC ICR cannot name (`>= 0xff`) and
entries beyond the four-AP bound are skipped and reported. `MAX_CPUS = 16`,
`MAX_APS = 4`.

Evidence: `kernel/src/acpi.rs` (`scan_rsdp`, `valid_rsdp`, `find_table`,
`parse_madt`, `apic_id_addressable`, `print_topology`), `kernel/src/smp.rs`
(`MAX_CPUS`, `MAX_APS`, `smp::init`); `make test-smp`, `make test-irq`.

## AP trampoline and long mode

### Memory layout

| Physical | Contents |
|----------|----------|
| `0x7000` | temporary 16-bit stack, grows down |
| `0x8000` | trampoline blob, SIPI vector `0x08` |
| `0x8e00` | 6-byte GDT pseudo-descriptor (limit 39, base `0x8e08`), then five descriptors: null, 32-bit code/data, 64-bit code/data |
| `0x8f00` | parameter block: CR3, RSP, entry address, CPU slot |

All of this is below 1 MiB, permanently reserved by the PMM, and covered by
the kernel identity map. `install_trampoline()` refuses to copy the blob if it
would reach the GDT block. One AP is started at a time; the single parameter
block is not reused while a late AP could still consume it.

### Real mode to 64-bit

```text
AP starts at CS:IP = 0x0800:0000 after the STARTUP IPI
  cli; cld; DS=ES=SS=0; SP=0x7000
  enable A20 through port 0x92 (bit 1; keep bit 0 clear)
  lgdt [0x8e00]
  CR0.PE = 1
  far jump 0x08:<32-bit label>
  32-bit: DS/ES/FS/GS/SS = 0x10
          CR4.PAE = 1
          CR3 = kernel PML4 (physical, from 0x8f00)
          EFER.LME = 1, EFER.NXE = 1
          CR0.PG | CR0.WP | CR0.PE = 1
          far jump 0x18:<64-bit label>
  64-bit: DS/ES/FS/GS/SS = 0x20
          RSP = [0x8f08]
          RDI = [0x8f18] (CPU slot)
          jmp [0x8f10] (Rust ap_main)
```

The BSP never returns to real mode. The AP runs on the BSP's kernel PML4,
which is below 4 GiB, so the 32-bit `mov cr3, eax` is enough. The blob is
position-dependent at `0x8000` and uses immediates and the parameter block.

### INIT-SIPI-SIPI

The BSP writes ICR high = `APIC ID << 24`, then:

| Step | ICR low | Notes |
|------|---------|-------|
| INIT | `0x000C4500` | delivery mode 5, level assert; wait 10 ms |
| SIPI | `0x00000608` | delivery mode 6, vector 8 (`0x8000`) |
| SIPI again | `0x00000608` | only after the first 2 s poll times out |

`send_ipi` waits for ICR delivery-status bit 12 with a bounded iteration count,
not PIT ticks, because an AP may send IPIs with interrupts disabled. The BSP
polls `PerCpu.online` with a TSC deadline. A dead AP costs at most about 2 s,
is reported as `TIMEOUT (stopping further AP bring-up)`, is quieted with
another INIT, and stops further AP startup for this boot. The BSP never hangs.
Every AP gets an 8 KiB boot stack from `pmm::alloc_contig(2)`; the stack top is
`pa + 0x2000 - 8`. It doubles as the AP idle task's kernel stack and is never
freed.

### AP-side initialisation

`ap_main(cpu)` runs in long mode on the kernel PML4 and:

1. `cpu::init_ap_features()`: clears `CR0.EM`/`CR0.TS`, sets
   `CR0.MP|WP`, `CR4.OSFXSR|OSXMMEXCPT|PGE`, and `SMEP`/`SMAP`/`PCIDE` when
   supported; `fninit`, `MXCSR = 0x1f80`.
2. `gdt::init_cpu(cpu, 0)`: builds a private GDT and 64-bit TSS, `lgdt`,
   `ltr`.
3. `set_gs_base(cpu)`: writes `IA32_GS_BASE` and the self pointer at `GS:0`.
   This must happen after the GDT load, because loading a segment selector in
   long mode resets the hidden GS base.
4. `idt::load()`: the IDT is identical on all CPUs; the TSS selector in its
   gates resolves through each CPU's private GDT.
5. Forces xAPIC mode, marks the LAPIC MMIO leaf uncached, enables the local
   APIC, masks LINT0/LINT1, calibrates the APIC timer, and sets `online`.
6. Spins with interrupts disabled until `START_SCHED`, then calls
   `sched::ap_start`.

`ap_start` installs the idle task, sets `TSS.rsp0`, starts the periodic APIC
timer at `pit::HZ` (1000 Hz), enables interrupts, and enters the idle loop.

Evidence: `kernel/src/trampoline.s`, `kernel/src/smp.rs` (`install_trampoline`,
`init`, `ap_main`, `release_aps`), `kernel/src/apic.rs` (`send_init`,
`send_sipi`, `calibrate_timer`, `start_timer`); `make test-smp`.

## Per-CPU state

`PerCpu` is 64-byte aligned and one per slot. It contains a self pointer at
`GS:0`, index, APIC ID, online/started flags, current/idle/pending task
pointers, idle hint, need-resched, tick/task-tick/switch counters, last PID,
APIC timer calibration, LAPIC version/SVR/uncached evidence, marked-worker
count, boot-stack top, TLB-shootdown acknowledgement and PCID epoch.

`this_cpu()` is a single `mov reg, gs:[0]`. If the pointer is not in the
`CPUS` array (very early boot or a reset segment load), the CPU is identified
by CPUID/xAPIC ID; this fallback keeps the AP boot path from silently using
`CPUS[0]`.

Each CPU has its own GDT and TSS; the IDT is shared. `gdt::set_kernel_stack`
writes the current CPU's `TSS.rsp0`; only the BSP updates the Linux syscall
stack global, because only the BSP runs Linux tasks.

The local APIC is xAPIC MMIO at the physical base (normally `0xFEE00000`).
`apic::force_xapic` clears `IA32_APIC_BASE[10]`, sets the global enable bit,
and marks the leaf that maps the LAPIC page `PCD|PWT`. Accesses are volatile
32-bit MMIO. On the BSP, `apic::connect_pic` routes LINT0 as ExtINT and
unmasks it so the 8259/PIT path keeps working; APs mask LINT0/LINT1 and never
take PIC interrupts.

IDT vectors used by SMP:

| Vector | Use |
|--------|-----|
| `0x41` | local APIC timer (EOI + `sched::on_tick`) |
| `0xf1` | reschedule IPI (EOI) |
| `0xf2` | TLB shootdown (EOI + local flush + ack) |
| `0xff` | spurious APIC interrupt (plain `iretq`) |

The APIC timer is periodic, divide-by-1, vector `0x41`. Calibration uses the
invariant TSC over a nominal 50 ms window, not PIT ticks (an AP cannot receive
the BSP-owned PIT). The TSC itself is calibrated against the PIT at boot. The
requested period is `per_ms * (1000 / HZ)`; `HZ = 1000`.

IPIs use physical destination and fixed delivery. The ICR delivery-status bit
is polled with a bounded loop; destination IDs `>= 0xff` are rejected rather
than truncated. Reschedule IPIs go only to CPUs that advertise `idle_hint`.

Evidence: `kernel/src/smp.rs` (`PerCpu`, `this_cpu`, `set_gs_base`,
`kick_idle_cpus`), `kernel/src/gdt.rs`, `kernel/src/idt.rs`,
`kernel/src/apic.rs`; `make test-smp`.

## Scheduler

The data structures are shared by all CPUs:

- `TASKS[320]` is a static array (~480 KiB of `.bss`; 1536 bytes per slot).
  A slot is recycled after `reap`; the slot index is the PID for native and
  kernel tasks, and a Linux thread's TID is a separate counter above
  `MAX_TASKS` so it cannot collide with a recycled slot. `vmm::MAX_TASKS` is
  an alias of `sched::MAX_TASKS` and sizes `PCID_SLOTS` and the kernel-stack
  window; the two must always move together.
- One global run queue: 32 priority FIFO lists plus a 32-bit ready bitmap.
  Every online CPU may take any task it is eligible to run.
- `Task.pinned_cpu`: `-1` = any CPU (kernel threads), otherwise a fixed CPU.
  Ring-3 native and Linux tasks and the shell are pinned to CPU 0. Per-CPU
  idle tasks are pinned to their CPU and never enqueued.
- One raw `SchedLock` (IRQ-disabled spinlock) protects the queues, task
  state/`on_rq`/`on_cpu`, slot allocation and idle pointers. Lock order:
  `IRQs off -> SCHED_LOCK -> PMM/VMM/heap/fdtable locks`. Nothing sleeps or
  allocates while it is held.

`pick_next_locked(cpu)` walks priorities from the bitmap and skips entries
whose `pinned_cpu` is another CPU; ineligible priorities are masked in a local
copy. APs therefore skip BSP-pinned ring-3 tasks but can take any eligible
kernel thread.

The outgoing task is published through the per-CPU `pending` slot, not before
the switch. `schedule` stores the previous task there, switches, and the
incoming task's resume path (`sched_publish_pending`, `task_start_kernel` or
`task_start_user`) clears `on_cpu` and enqueues it if `READY`. A task is never
visible to another CPU while its context is still on the old CPU.

Each switch updates `TSS.rsp0` and the BSP Linux syscall stack, switches
CR3/PCID when `pml4` changes, restores `IA32_FS_BASE`/`IA32_KERNEL_GS_BASE`,
and saves/restores FPU state. CR4.PGE is toggled in the non-PCID fallback so
global identity-map entries cannot shadow a Linux task's private low window.

### Idle and timer paths

Each CPU has a private idle task. `pick_next_locked` returns null when no
queued task is eligible; `schedule` falls back to that CPU's idle. Idle tasks
are not run-queue entries. The idle loop re-checks the queue before `hlt`; the
incoming context's `sched_publish_pending` may just have enqueued a task.
BSP idle wakes from the PIT; AP idle wakes from its local APIC timer. Idle CPUs
set `idle_hint`, and an enqueue sends a reschedule IPI to cut wake-up latency.

`on_tick` increments per-CPU `ticks`/`task_ticks`, wakes sleepers under the
scheduler lock, and preempts user tasks by quantum. Kernel tasks are only
preempted at explicit `yield_now`/`schedule` points, because the syscall and
VFS paths are not fully preemption-safe. A kernel thread that never schedules
cannot be timer-preempted.

`print_stats` emits a per-CPU heartbeat every two seconds when more than one
CPU is online: `t` = timer interrupts observed, `w` = interrupts while a
non-idle task was current, `s` = completed context switches, `p` = last PID
selected. It also prints cumulative TLB shootdowns/acks/timeouts and the ready
queue depth.

### Zombie reclamation and reparenting

A scheduler slot is only recyclable once no task can observe it. Two rules
ensure a zombie does not outlive that point:

- **Reparenting.** When the last thread of a process exits — normal
  `exit_group`, a fatal signal, `kill`, or `terminate` — `sched` moves every
  child whose `parent` names that process to the boot reaper (`ksh`, recorded
  in `REAPER_SLOT` when `init` creates it). The child's `orphaned` flag is set.
  Live children keep running; they simply acquire a new `ppid`. The parent
  identity is `(slot, parent_gen)`, not the slot alone: `parent_gen` is the
  parent's `group_gen` at spawn time, so a task that lands in a recycled slot
  never inherits another process's zombies. Before this, a dying parent left
  its children pointing at a slot that would later hold an unrelated task, and
  nothing collected them — the leak that filled the 128-slot table during a
  Firefox session (124 live, highest PID 127, content process `state=5`).
- **A periodic sweep.** `on_tick` sets `SWEEP_DUE` at most every
  `SWEEP_INTERVAL_MS` (250 ms). The pass itself runs in `schedule()`
  (`run_due_sweep`), never in the timer interrupt and never from the shell
  prompt, because `reap` tears down page tables and runs a TLB shootdown.
  Each pass releases at most `SWEEP_BATCH = 32` slots, so the code is bounded
  at the interrupt-adjacent boundary and the sustained drain rate is
  128 slots/s.

The sweep releases a zombie only when **no live parent can still `wait4` it**:
`orphaned == 0` and a matching live `(parent, parent_gen)` means the zombie is
skipped, however old it is (Linux semantics — a parent may wait arbitrarily
late and must see the real exit status). Otherwise the slot is uncollectable:
its parent exited, was SIGKILLed, or its slot was recycled. Such a zombie is
held for `ORPHAN_GRACE_MS` (10 s) so a late `ps` still sees it, and released
immediately once the table is ≥75% full (`SWEEP_PRESSURE_PCT`). Spawn paths
also call `reclaim_for_spawn` before taking `SCHED_LOCK`, so a fast fork storm
cannot be refused while the table holds only uncollectable zombies. Every
release prints one line:

```text
sched: zombie sweep reclaimed 32 slot(s) (used=208 max=320 swept=32 alloc-fail=0)
```

A failed allocation names its cause instead of surfacing as a bare `ENOMEM`:

```text
sched: no free task slot (native fork: used=320 max=320 swept=0 orphans=0 fail=1)
```

Only the group leader is waitable, so `CLONE_THREAD` siblings are excluded
from the sweep; `reap_dead_threads` owns those slots. `wait4` semantics are
unchanged: the sweep never touches a zombie a live parent can still collect,
and `finalize_reap` (the `exited (-1)` regression guard) is not on this path.

Evidence: `kernel/src/sched.rs` (`reparent_children`, `sweep_zombies_once`,
`run_due_sweep`, `reclaim_for_spawn`, `report_slot_exhaustion`).

### Kernel-stack reuse

Kernel stacks live in the high-half `KSTACK_BASE`, 64 KiB per slot with the
first page unmapped as a guard. Their PTEs are not global. The scheduler keeps
a bounded 8-slot per-CPU LIFO cache:

1. A reaped stack is pushed onto the local cache; its PTEs stay mapped, so
   reuse does not unmap or broadcast.
2. The next owner's 60 KiB is cleared before the slot is handed out.
3. On cache overflow, the scheduler unmaps the stack, calls
   `smp::tlb_shootdown()`, and only then returns the physical pages to the
   PMM.

This prevents a stale TLB entry on another AP from aliasing a newly allocated
kernel stack. Without the shootdown, reusing a stack VA across CPUs would be
unsafe.

### BSP-only work

Ring-3 native tasks, Linux tasks, the shell, VFS writes, console output and
legacy device polling stay on the BSP. The global queue makes this possible:
APs skip `pinned_cpu == 0` entries. Kernel threads created by `create_kernel`
are unpinned and migrate/steal normally. The boot path creates one such task,
`smpstress`, when more than one CPU is online; `bench` also creates unpinned
workers. The audio pump and other shell-facing workers are explicitly pinned
to CPU 0.

Evidence: `kernel/src/sched.rs` (`Task.pinned_cpu`, `SchedLock`,
`pick_next_locked`, `sched_publish_pending`, `schedule`, `on_tick`,
`alloc_kstack`, `release_kstack_cached`), `kernel/src/sched_asm.s`;
`make test-smp`.

## IPIs and TLB shootdown

`vmm::flush_tlb()` uses INVPCID when CR4.PCIDE is enabled and a CR3 reload
otherwise. `smp::tlb_shootdown()`:

1. flushes the calling CPU;
2. serialises with `TLB_LOCK`;
3. publishes a sequence number and sends vector `0xf2` to every other online
   CPU;
4. polls each target's `tlb_ack` until all have acknowledged or a 200 ms
   TSC-based deadline expires;
5. counts shootdowns, acknowledgements, targets and timeouts (the `tlb`
   fields in the heartbeat and the stress line).

The target's `on_tlb_ipi` flushes locally and stores the sequence number. A
timeout is reported and counted; the reaper still proceeds, so a stuck CPU can
leave a stale mapping. A dedicated round is run by the boot stress task so the
evidence exists even when no stack is recycled.

Evidence: `kernel/src/smp.rs` (`tlb_shootdown`, `on_tlb_ipi`, `tlb_stats`),
`kernel/src/apic.rs` (`send_tlb_ipi`), `kernel/src/vmm.rs`
(`flush_tlb`); `make test-smp`.

## Verification

`make test-smp` is the gate. It boots the same images with an explicit CPU
count and checks the kernel's own counters and log markers:

| Run | Image | CPUs | Required evidence |
|-----|-------|-----:|-------------------|
| 1 | `ferrum-bios.img` | 1 | uniprocessor transcript: no BSP-APIC bring-up, AP-online, stress or heartbeat lines |
| 2 | `ferrum-bios.img` | 4 | four MADT CPUs, four online, BSP xAPIC uncached, AP1-AP3 online with non-zero timers, TLB shootdown with exactly three targets/acks and zero timeouts, one stress worker per CPU with non-zero `worker_runs`, four-CPU heartbeat |
| 3 | `ferrum-uefi.img` | 4 | same as run 2 on UEFI |

`SMP_CPUS` defaults to 4; `SMP_REGRESS=1` (default) then runs `make test`,
`make test-threads`, `make test-linux`, `make test-ptyjob`,
`make test-wayland-native` and `make verify` at the stock uniprocessor
setting. `SMP_REGRESS=0` runs the boot matrix only.

The harness rejects `KERNEL PANIC`, `KERNEL EXCEPTION`, `#UD`, `#GP` and
`sched lock stall`. For multi-CPU runs it requires the BSP line

```text
smp: BSP apic <id> xAPIC base 0x<addr> uncached=1 version 0x... svr 0x...
```

and every AP line

```text
smp: cpu <n> apic <id> online (LAPIC 0x... ver 0x... svr 0x... uncached=1 timer <n> ticks/ms)
```

with a non-zero timer. The TLB line must report `targets = online - 1`,
`acks >= targets`, and `timeouts = 0`. The stress line must report at least
one worker per online CPU, more than 100 yields, non-zero task-tick deltas on
at least two CPUs including one AP, and a non-zero `worker_runs` entry for
every CPU. The two-second `smp: t=` line must list every online CPU with a
non-zero timer count.

A manual cap check is documented in `tests/smp/README.md`:

```sh
python3 tests/smp/smp_test.py --image build/ferrum-bios.img \
    --smp 8 --expect-online 5 --log build/smp8-bios.log
```

It requires the AP-cap message and five online CPUs (BSP plus four APs). This
is a policy check, not a speed measurement: the gate measures distribution and
liveness (timer interrupts, marked worker code, context switches, IPI acks),
not multi-core throughput. No SMP speedup claim is made.

Transcripts are written with `--log` (normally under `build/`). A test that was
not run is not evidence.

Evidence: `Makefile` (`test-smp`, `SMP_CPUS`, `SMP_REGRESS`),
`tests/smp/smp_test.py`, `tests/smp/README.md`.

## Limits

- **x2APIC register mode is not implemented.** The kernel parses x2APIC MADT
  entries but forces xAPIC MMIO by clearing `IA32_APIC_BASE[10]`. Entries whose
  APIC ID cannot be named by the 8-bit xAPIC ICR (`>= 0xff`) are skipped. A
  machine that cannot leave x2APIC mode would need the MSR path.
- **At most four APs are started.** `MAX_APS = 4` is a policy bound. The
  per-CPU arrays cover 16 slots, but no test or audit exists for a fifth AP.
  `-smp 8` proves that extra enabled CPUs are skipped, not started.
- **No NUMA/SRAT awareness.** There is no SRAT/SLIT parsing, memory affinity,
  CPU locality or NUMA-aware allocation.
- **IOAPIC routing and MSI/MSI-X are BSP-only.** ISA IRQ1/4/12 can go through
  the IOAPIC and NVMe uses one MSI-X vector (see [IRQ.md](IRQ.md)). The PIT
  stays on the PIC/ExtINT path. There is no MSI steering or AP-owned device
  interrupt routing.
- **No CPU hotplug, parking, suspend/resume or S3/S4.** A failed AP is
  excluded permanently and bring-up stops for that boot; a late AP is parked.
- **No load-balancing policy or real affinity.** All CPUs take from one FIFO
  queue; there is no migration cost model, cache affinity, priority boost for
  woken tasks, or per-CPU run queue. Linux `sched_setaffinity` accepts a
  self-mask but does not migrate; `sched_getaffinity` reports CPU 0.
- **No Linux-task SMP.** Ring-3 native and Linux tasks are pinned to CPU 0
  because VFS, console, disk, network, GUI and syscall paths assume serialised
  access. Only kernel threads run on APs.
- **Kernel-thread preemption is cooperative.** The timer sets `need_resched`
  for a kernel task but does not switch kernel contexts; a kernel thread that
  never calls `schedule` cannot be preempted.
- **AP boot stacks are never freed.** Each AP's 8 KiB stack is also its idle
  task's kernel stack.
- **TLB shootdown is bounded and best effort.** It waits at most 200 ms; a CPU
  that does not acknowledge is reported, and the reaper proceeds.
- **The AP trampoline is QEMU-tested only.** It assumes A20 can be enabled
  through port `0x92`, the firmware leaves APs in wait-for-SIPI, and the
  INIT/SIPI timeout is adequate. No physical-hardware validation is claimed.
- **The shell's `cpuinfo` trailer is stale:** it ends with `scheduler online:
  1 BSP`; the boot `scheduler: ... N CPU(s) online` line and `smp: t=` are authoritative.
- **The task table is a fixed 320-slot `.bss` array, not RAM-derived.** Linux
  derives `threads-max` from memory; FerrumOS does not, so one application
  with hundreds of threads can still starve every other one. The sweep bounds
  the *zombie* half of that pressure, not the live half. `SYS_PS` and
  `SysInfo.tasks` also cap their snapshot at 64/128 entries, so a `ps` on a
  full table shows a truncated view (the kernel log has the real counts).
- **Orphan reclamation assumes the reaper never exits.** `ksh` is the boot
  reaper and is not killable (`kill` rejects `id <= 1`, the shell is pinned,
  and there is no `exec` of it). If a future init could exit, its zombies
  would need a reaper chain.
- **`ORPHAN_GRACE_MS` is policy, not a POSIX guarantee.** A zombie whose
  parent is alive is never swept; an orphan is readable for 10 s (or less
  under ≥75% pressure). Linux keeps orphans until `wait4`; here only the
  boot reaper could ever collect them, and it does not `wait4` arbitrary
  children.

Evidence: `kernel/src/smp.rs` (`MAX_APS`, `init`, `ap_main`),
`kernel/src/apic.rs`, `kernel/src/ioapic.rs`, `kernel/src/sched.rs`
(`create_user`, `create_kernel_on`), `kernel/src/linux.rs`
(`sys_sched_setaffinity`, `sys_getaffinity`), `kernel/src/shell.rs`
(`cpuinfo`); `make test-smp`.
