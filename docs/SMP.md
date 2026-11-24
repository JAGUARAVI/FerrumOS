# SMP bring-up and multi-core scheduling

Status: **application processors boot and run kernel threads**.  The scheduler
has per-CPU current/idle state, a global bitmap run queue, per-CPU local APIC
timers and IPIs.  The M1 policy starts at most **four APs (five CPUs
online)** even when the MADT describes more; the per-CPU arrays cover 16
slots for a later M2.  Ring-3 (native and Linux) tasks remain pinned to the
BSP, as does the shell, because the syscall/VFS/console/driver layers are not
generally SMP-safe yet.  This document records the exact bring-up sequence,
the invariants, the evidence, and the remaining gaps.

Tested on QEMU 8.2.2 (`-M q35 -cpu max`, TCG, no `/dev/kvm`) with `-smp 1`,
`-smp 2`, `-smp 4` and `-smp 8` (the last demonstrates the four-AP cap).
`make test-smp` runs the boot matrix and the single-CPU regression suites.

---

## 1. Discovery (M0)

The BIOS loader hands the kernel `rsdp = 0`; the kernel therefore scans for the
RSDP itself (`acpi::scan_rsdp`).  The UEFI loader walks the UEFI configuration
table for `ACPI 2.0`/`ACPI 1.0` and passes that physical RSDP in `BootInfo`;
`acpi::init` validates the hint and falls back to the EBDA/ROM scan when it is
zero or malformed:

1. read the EBDA segment from physical `0x40e`; if it is in
   `0x8000..0xa0000`, scan its first 1 KiB in 16-byte steps;
2. scan `0xe0000..0xfffff` in 16-byte steps;
3. accept `"RSD PTR "` with a valid 20-byte checksum (and, for ACPI 2.0+,
   a valid extended checksum and bounded length).
   XSDT/RSDT entries and every table header are bounds-checked and
   checksum-validated before the MADT is parsed.

`acpi::parse_madt` then records, in MADT order:

| MADT type | Meaning | Recorded |
|-----------|---------|----------|
| 0  | Processor Local APIC | APIC ID, enabled flag |
| 9  | Local x2APIC | 32-bit APIC ID, enabled flag, `x2APIC` marker |
| 1  | IOAPIC | ID, MMIO address, GSI base |
| 2  | Interrupt Source Override | bus, source IRQ, GSI, polarity/trigger |
| 5  | Local APIC address override | 64-bit LAPIC base |

`acpi::print_topology()` emits the raw topology.  The BSP APIC ID comes from
CPUID (`leaf 0x0b:EDX` when available, else `leaf 1:EBX[31:24]`).  The actual
local APIC MMIO base is read from `IA32_APIC_BASE` and cross-checked with the
MADT value.  MADT processor entries are accepted only when ACPI flags bit 0
(the Enabled bit) is set; a vendor entry with a zero flags field is treated as
disabled rather than trusting a reserved encoder.  The LAPIC base override is
accepted only when it is page aligned, inside the identity-mapped physical
range, and not inside usable RAM (`pmm::overlaps_usable`); otherwise the
architectural default `0xFEE00000` is retained.

Observed with `-smp 4`:

```text
smp: 4 CPUs, BSP id 0, LAPIC 0xfee00000
smp:   madt cpu0 apic id 0 enabled
smp:   madt cpu1 apic id 1 enabled
smp:   madt cpu2 apic id 2 enabled
smp:   madt cpu3 apic id 3 enabled
smp:   madt ioapic0 id 0 addr 0xfec00000 gsi base 0
smp:   madt iso0 bus 0 irq 0 -> gsi 2 flags 0x0000 (active-high,edge)
irq: IOAPIC0 id 0 at 0xfec00000 ver 0x170020, 24 entries masked
irq: IOAPIC0 irq1 -> gsi1 vec 0x21 active-high edge (PIC masked)
irq: IOAPIC0 irq4 -> gsi4 vec 0x24 active-high edge (PIC masked)
irq: IOAPIC0 irq12 -> gsi12 vec 0x2c active-high edge (PIC masked)
irq: legacy IOAPIC routing on, PIT on PIC/ExtINT (3 IOAPIC route(s), MSI vectors 0x60-0x7f)
```

See `docs/IRQ.md` for the IOAPIC/MSI details and `make test-irq`.

The per-CPU arrays are sized `smp::MAX_CPUS = 16`; **M1 starts at most
`smp::MAX_APS = 4` APs**.  APIC IDs that cannot be named by an xAPIC ICR
(`>= 0xff`), duplicate IDs and extra enabled MADT entries are skipped and
reported; they never become scheduler slots.  This is a policy bound, not a
hardware limit.

---

## 2. AP trampoline and long mode (M1)

### Memory layout

| Physical | Contents |
|----------|----------|
| `0x7000` | temporary 16-bit stack, grows down |
| `0x8000` | trampoline blob (SIPI vector `0x08`), copied from `trampoline.s` |
| `0x8e00` | 6-byte GDT pseudo-descriptor (limit 39, base `0x8e08`) |
| `0x8e08` | 5 GDT descriptors (null, 32-bit code/data, 64-bit code/data) |
| `0x8f00` | parameter block: CR3, RSP, entry address, CPU slot |

All of this is below 1 MiB, permanently reserved in the PMM, and covered by
the kernel identity map.  The blob is 156 bytes; `install_trampoline()` refuses
to copy if it would reach the GDT block.

### Real mode -> 32-bit -> 64-bit

```text
AP starts at CS:IP = 0x0800:0000 after the STARTUP IPI
  cli; cld; DS=ES=SS=0; SP=0x7000
  enable A20 through port 0x92 (bit 1; keep bit 0 clear)
  lgdt [0x8e00]
  CR0.PE = 1
  far jump 0x08:<32-bit label>            (EA offset16 selector16)
  32-bit: DS/ES/FS/GS/SS = 0x10
          CR4.PAE = 1
          CR3 = kernel PML4 (physical, from 0x8f00)
          EFER.LME = 1, EFER.NXE = 1
          CR0.PG | CR0.WP | CR0.PE = 1
          far jump 0x18:<64-bit label>    (EA offset32 selector16)
  64-bit: DS/ES/FS/GS/SS = 0x20
          RSP = [0x8f08]
          RDI = [0x8f18] (CPU slot)
          jmp [0x8f10] (Rust `ap_main`)
```

The BSP is never returned to real mode.  The AP runs on the BSP's kernel PML4;
`kernel_pml4_phys()` is below 4 GiB so the 32-bit `mov cr3, eax` is sufficient.

### INIT-SIPI-SIPI

One AP is started at a time.  The BSP writes ICR high = `APIC ID << 24`, then:

| Step | ICR low | Notes |
|------|---------|-------|
| INIT | `0x000C4500` | delivery mode 5, level assert; wait 10 ms |
| SIPI | `0x00000608` | delivery mode 6, vector 8 (`0x8000`) |
| SIPI again | `0x00000608` | only after the first 2 s poll timed out |

`send_ipi` waits for ICR delivery-status bit 12 with a bounded iteration count
(not PIT ticks, because APs send IPIs with interrupts disabled).  The BSP polls
`PerCpu.online` with a TSC deadline; a dead AP costs at most ~2 s, is reported
as `TIMEOUT (stopping further AP bring-up)`, and is re-sent INIT.  Bring-up
then stops for this boot: the single trampoline parameter block is never
reused while a late AP could still consume it.  The BSP never hangs.

Every AP gets its own 8 KiB boot stack from `pmm::alloc_contig(2)`.  The stack
top is `pa + 0x2000 - 8`; the AP idles on this stack, so it is intentionally
never freed (see gaps).

### AP-side initialisation

`ap_main(cpu)` then:

1. `cpu::init_ap_features()`: CR0.EM/TS clear, MP|WP set; CR4.OSFXSR,
   OSXMMEXCPT, PGE; `fninit`, MXCSR `0x1f80`.
2. `gdt::init_cpu(cpu, 0)`: private GDT and 64-bit TSS, `lgdt`, `ltr`.
3. `set_gs_base(cpu)`: `IA32_GS_BASE = &CPUS[cpu]`.  **This must happen after
   the GDT load**: `mov gs, selector` resets the hidden GS base in long mode.
4. `idt::load()`: the IDT is identical on all CPUs (the TSS selector in the
   gates resolves through each CPU's private GDT).
5. Force xAPIC mode (`IA32_APIC_BASE` bit 10 cleared, bit 11 set), mark the
   LAPIC MMIO page uncached, enable the local APIC, mask LINT0/LINT1,
   calibrate the APIC timer, set online.
6. Spin (interrupts disabled) until `START_SCHED`, then `sched::ap_start`.

---

## 3. Per-CPU infrastructure (M2)

* **Per-CPU state** (`smp::PerCpu`, 64-byte aligned, one per slot): self
  pointer at `GS:0`, index, APIC ID, online, current/idle/pending task
  pointers, idle hint, need-resched, timer and task tick counters, switch
  counter, last PID, APIC timer calibration, LAPIC version/SVR/uncached
  evidence, a marked-worker counter, boot-stack top, TLB-shootdown ack.
* **GS base**: `set_gs_base` writes `IA32_GS_BASE` (MSR `0xC0000101`) and
  clears/stores a self pointer at `GS:0`.  `this_cpu()` is a single
  `mov reg, gs:[0]`, so the syscall/timer/switch paths do not execute `rdmsr`.
  If the pointer is not in the `CPUS` array (very early boot or a reset
  segment load), the CPU is identified by CPUID/xAPIC ID.  This fallback is
  what keeps the AP boot path from silently using `CPUS[0]`.
* **GDT/TSS**: `gdt::init_cpu` builds a descriptor table and TSS per CPU.
  `gdt::set_kernel_stack` writes the current CPU's `TSS.rsp0` and the Linux
  syscall entry's stack global.
* **IDT**: one shared table, loaded on each CPU.  Four extra vectors are
  installed from `idt.rs`:
  * `0x41` local APIC timer (EOI + `sched::on_tick`)
  * `0xF1` reschedule IPI (EOI)
  * `0xF2` TLB shootdown (EOI + CR3 reload + ack)
  * `0xFF` spurious APIC interrupt (plain `iretq`)
* **Local APIC**: xAPIC MMIO at the physical base (normally `0xFEE00000`).
  The kernel forces xAPIC mode by clearing `IA32_APIC_BASE[10]`, then walks
  the kernel identity map and sets `PCD|PWT` on the leaf that maps the LAPIC
  page (`apic::mark_page_uncached`).  The page is already supervisor-only.
  All accesses are `read_volatile`/`write_volatile` 32-bit MMIO.  The BSP
  explicitly routes LINT0 as ExtINT and unmasks it (`apic::connect_pic`),
  otherwise enabling the local APIC would silently take the 8259 PIC's
  IRQ0/PIT away from the CPU.  APs mask LINT0/LINT1 so the PIC remains
  BSP-private.
* **APIC timer**: periodic mode, divide-by-1, vector `0x41`.  Calibration is
  against the invariant TSC over a measured ~50 ms window (not PIT ticks,
  which an AP cannot receive; the TSC itself is calibrated against the PIT at
  boot), producing ~1.0–1.2 million ticks/ms on QEMU TCG.  The requested
  period is `per_ms * (1000 / HZ)`; the scheduler tick rate is 1000 Hz.
* **IPIs**: physical destination, fixed delivery; ICR delivery status polled
  with a bounded loop.  Destination IDs above 255 are rejected instead of
  truncated.  Reschedule IPIs only go to CPUs that advertise `idle_hint`.
* **PIT/PIC** remain on the BSP and provide the global monotonic tick source
  and legacy IRQs (keyboard, serial, mouse).  APs never take PIC interrupts.

---

## 4. Scheduler (M3)

### Data structures

* `TASKS[N]` is a static array of 128 task slots; a slot is recycled after
  `reap`.
* One **global run queue**: 32 priority FIFO lists plus a 32-bit ready bitmap.
  Every online CPU may steal any eligible task from any priority.
* `Task.pinned_cpu`: `-1` = any CPU (kernel threads), otherwise a fixed CPU.
  Ring-3 tasks and the shell are pinned to CPU 0.  Per-CPU idle tasks are
  pinned to their CPU and are **never enqueued**.
* Locking: one raw `SchedLock` (IRQ-disabled spinlock) protects the queues,
  task state/`on_rq`/`on_cpu`, slot allocation and idle pointers.  Lock order:
  `IRQs off -> SCHED_LOCK -> PMM/VMM/pipe/net locks`.  The scheduler never
  calls a sleeping function while holding the lock.

### Context switch

`kernel/src/sched_asm.s` has one atomic switch routine:

```asm
sched_switch(prev_rsp, next_rsp):
    push rbx; push rbp; push r12; push r13; push r14; push r15
    mov [rdi], rsp          ; save the outgoing task
    mov rsp, rsi            ; load the incoming task
    xor eax, eax
    pop r15 ... pop rbx
    ret                     ; new task: task_start_*; resumed: schedule
```

The important property is that the save and the register load happen in one
asm block.  A previous split `sched_save`/`sched_restore` pair was incorrect:
after `sched_save` returned, the subsequent `call sched_restore` overwrote the
saved return address at `[saved_rsp+48]` (the slot was below the live RSP).
Resuming the idle task then returned into whatever code was after that call.
The single routine fixes that, and the `add rsp, 48` workaround is gone.

The outgoing task is published by a **per-CPU pending slot**, not before the
switch: `schedule` sets `pc.pending = prev`, switches, and the incoming task's
resume path (or `task_start_kernel`/`task_start_user`) calls
`sched_publish_pending()`.  Only then does the previous task become visible to
other CPUs.  This prevents another CPU from picking a task whose context is
still on the old CPU.

`switch` also:

1. sets `TSS.rsp0` and the Linux syscall stack to the next task's kernel stack;
2. switches CR3 when `pml4` differs, toggling CR4.PGE so the kernel's global
   identity-map entries cannot shadow a Linux task's private low window;
3. restores `IA32_FS_BASE`, saves/restores the FXSAVE area (lazy or eager),
   and on the BSP only calls `linux::flush_pending_mm` (the pending-mm list is
   BSP-private).

### Idle and timer paths

* Each CPU has a private idle task.  `pick_next_locked` returns `None` when no
  queued task is pinned-eligible; `schedule` falls back to that CPU's idle.
  Idle tasks are not run-queue entries.  After returning from `schedule`, the
  idle loop re-checks the queue before halting: the incoming context's
  `sched_publish_pending` may just have enqueued a task.
* BSP idle wakes from the PIT; AP idle wakes from its local APIC timer.  Idle
  CPUs set `idle_hint`; an enqueue sends a reschedule IPI to idle CPUs to cut
  wake-up latency.
* `on_tick` increments per-CPU `ticks`/`task_ticks`, wakes sleepers under the
  scheduler lock, and preempts user tasks by quantum.  Kernel tasks are only
  preempted at explicit `yield_now`/`schedule` points because the syscall and
  VFS paths are not preemption-safe.

### Kernel-stack reuse

Kernel stacks live in the high-half `KSTACK_BASE` slot.  Their PTEs are not
global.  The perf-entry kernel adds a bounded 8-slot per-CPU LIFO cache:

1. a reaped stack is pushed onto the local cache; its PTEs stay mapped, so
   reuse does not unmap or broadcast;
2. the next owner's 60 KiB is cleared before the slot is handed out;
3. cache overflow takes the old path: the scheduler lock serialises
   `vmm::unmap_kstack`, `smp::tlb_shootdown()` sends vector `0xF2` to every
   other online CPU and waits (TSC-bounded, 200 ms) for each `tlb_ack`, and
   only then are the physical pages returned to the PMM and the slot marked
   free.

This prevents a stale TLB entry on another AP from aliasing a newly allocated
kernel stack.  Without this shootdown, reusing a stack VA across CPUs would be
unsafe.  The first cache build returned the slot base (guard page) instead of
`base + 64 KiB`; that was fixed before the merged kernel.  The boot stress task also performs an explicit round before spawning
workers and prints
`smp: tlb shootdown ok=1 rounds=1 targets=3 acks=3 timeouts=0 us=...`; the
SMP test requires `ok`, the exact peer count and zero timeouts.

### BSP-only work

Ring-3 tasks (native and Linux), the shell, VFS writes, console output and the
legacy device polling stay on the BSP.  The global run queue makes this
possible: APs skip `pinned_cpu == 0` entries.  Kernel threads created by the
boot SMP stress task and by `bench` are unpinned and migrate/steal normally.

---

## 5. Verification (M4)

### Boot

`-smp 1`: unchanged single-CPU behaviour (`smp: 1 CPUs`, `1 CPU(s) online`);
`make test` still exercises this path.

`-smp 2` and `-smp 4`: all APs report online with their APIC IDs, the LAPIC
version/SVR readback, the uncached-MMIO check and timer calibration:

```text
smp: BSP apic 0 xAPIC base 0xfee00000 uncached=1 version 0x50014 svr 0x1ff
smp: cpu 1 apic 1 online (LAPIC 0xfee00000 ver 0x50014 svr 0x1ff uncached=1 timer 1117365 ticks/ms)
smp: cpu 2 apic 2 online (LAPIC 0xfee00000 ver 0x50014 svr 0x1ff uncached=1 timer 1117599 ticks/ms)
smp: cpu 3 apic 3 online (LAPIC 0xfee00000 ver 0x50014 svr 0x1ff uncached=1 timer 1117008 ticks/ms)
  scheduler: O(1) global bitmap queues, 4 CPU(s) online, preemptive
```

`-smp 8` shows the M1 policy cap: MADT reports 8 CPUs, four APs are started,
three enabled APs are skipped, and five CPUs are online.

### Boot-time SMP stress

When more than one CPU is online, `sched::init` creates an `smpstress` kernel
task.  It performs an explicit TLB-shootdown round, spawns one CPU-bound
worker per online CPU, lets them run for 400 ms through the global run queue,
kills/reaps them, and prints per-CPU `task_ticks` deltas plus a marked-code
`worker_runs` count.  `-smp 1` never creates it.

Observed with `-smp 4` (BIOS):

```text
smp: tlb shootdown ok=1 rounds=1 targets=3 acks=3 timeouts=0 us=6439
smp: stress 4 workers, 400 ms, 112646 yields, task_ticks 342 280 288 256, worker_runs 22979 29228 30561 29878
```

Observed with `-smp 4` (UEFI):

```text
smp: tlb shootdown ok=1 rounds=1 targets=3 acks=3 timeouts=0 us=2550
smp: stress 4 workers, 400 ms, 171231 yields, task_ticks 303 278 264 236, worker_runs 31074 47475 49712 42970
```

Every CPU (BSP and all three APs) executed marked stress-worker code.  The
two-second heartbeat line follows and is not printed with `-smp 1`:

```text
smp: t=4000ms | cpu0 a0 t3948 w268 s15996 p0 | cpu1 a1 t3876 w226 s21419 p1 |
cpu2 a2 t3876 w270 s23187 p2 | cpu3 a3 t3852 w233 s21104 p3 | tlb s5 a15 to0 | rq=0
```

Fields: `t` = timer interrupts observed, `w` = timer interrupts while a
non-idle task was current, `s` = completed context switches, `p` = last PID
selected on that CPU; `tlb` is the cumulative shootdown/ack/timeout count.
In an idle 66-second run all four CPUs stayed within ~0.3% of each other on
`t`, so no AP was lost.

Run the dedicated harness:

```sh
make test-smp                 # -smp 1 + -smp 4 BIOS, -smp 4 UEFI, then 1-CPU suites
make test-smp SMP_REGRESS=0   # boot matrix only
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 1 --log build/smp1-bios.log
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 4 --log build/smp4-bios.log
python3 tests/smp/smp_test.py --image build/ferrum-uefi.img --mode uefi --smp 4 --log build/smp4-uefi.log
python3 tests/smp/smp_test.py --image build/ferrum-bios.img --smp 8 \
    --expect-online 5 --log build/smp8-bios.log
```

The harness fails on any `KERNEL PANIC`, `KERNEL EXCEPTION`, `#UD`, `#GP` or
`sched lock stall` string.  It requires the BSP uncached/xAPIC line, every AP
online line with a non-zero timer, `tlb shootdown ok=1` with the exact peer
count and zero timeouts, one worker per online CPU with non-zero
`task_ticks` **and** `worker_runs`, and a complete `smp: t=` heartbeat listing
every online CPU.  For `-smp 1` it additionally requires the absence of all
AP/stress/heartbeat markers.

### Kernel size (A26 layout)

The SMP changes preserve the 16 MiB kernel base and the 64 MiB growth bound
(measured after this M1 hardening):

```text
__kernel_start = 0x01000000
__kernel_end   = 0x014be000
__stack_top    = 0x0153e000
image + stack  = 5.25 MiB of the 64 MiB bound
build/kernel.bin = 3,486,400 bytes
```

The linker assertions (`__kernel_start == 0x01000000` and
`__stack_top <= __kernel_start + 0x04000000`) pass.  No 1 MiB/4 MiB
assumptions were reintroduced; loaders and `tools/mkdisk.py` are unchanged.

### Regression suites (stock `-smp 1`)

```text
make test
  26 passed, 0 failed, 0 skipped   (BIOS)
  26 passed, 0 failed, 0 skipped   (UEFI)
  RESULT: PASS

make test-linux     PASS  (ABI, static/glibc/PIE, mmap; IPC/process suite)
make test-threads   PASS  (7/7 pthread tests)
make test-ptyjob    PASS  (8/8 controlling-terminal/job-control tests)
make test-wayland-native PASS (compositor + real libwayland-client)
make verify         21/21 BIOS + 21/21 UEFI checks
```

These are the suites required for the SMP milestone and were rerun against
this tree.  The wider baseline suites (`make test-fs`, `test-browser`,
`test-nativejs`, `test-dom`) were not rerun for this M1 change and remain at
their previously recorded status; none of their source files changed here.

The idle loop re-checks the run queue after `schedule` returns and clears
`need_resched` on every real switch.  Without that fix, a task published by
the incoming idle context waited for the next PIT tick, making the
pre-existing user benchmark take 130–200 s; with it the case runs in
~0.25 s and the default 120 s harness timeout is ample.

## 6. Remaining limits (honest)

* **x2APIC register mode is not implemented.**  The kernel parses x2APIC MADT
  entries but forces xAPIC MMIO by clearing `IA32_APIC_BASE[10]`.  Entries
  whose APIC ID cannot be named by the 8-bit xAPIC ICR (`>= 0xff`) are skipped
  and reported.  A machine that cannot leave x2APIC mode would need the MSR
  access path.
* **M1 starts at most four APs.**  `smp::MAX_APS = 4` is a policy bound; the
  arrays cover 16 slots but no test or audit exists for a fifth AP.
  `-smp 8` proves that extra enabled CPUs are skipped, not started.
* **No NUMA/SRAT awareness.**  `acpi` parses MADT only; there is no SRAT/SLIT,
  memory affinity, CPU locality or NUMA-aware allocation.
* **IOAPIC routing and MSI/MSI-X are BSP-only M1**, with no interrupt
  remapping.  ISA IRQ1/4/12 go through the IOAPIC and NVMe uses one MSI-X
  vector (`docs/IRQ.md`).  The PIT stays on the PIC/ExtINT path; PCI link
  routing, level-triggered PCI IRQs, MSI steering and interrupts owned by an
  AP are not implemented.
* **No CPU hotplug, suspend/resume, S3/S4 or AP parking.**  An AP that fails
  bring-up is excluded permanently and stops further AP bring-up for that
  boot (the trampoline parameter block is not reused); a late AP would find
  no idle task and is parked by `sched::ap_start`.  There is no CPU
  online/offline control.
* **No per-CPU load balancing policy or affinity API.**  All CPUs steal from
  one FIFO queue; there is no migration cost model, no cache affinity, no
  priority boost for woken tasks and no user-visible `sched_setaffinity`
  beyond the existing test stub.  `pinned_cpu` is the only affinity knob.
* **No Linux-task SMP.**  VFS, console, disk, network, GUI and the syscall
  paths still assume serialised access from the BSP.  Ring-3 native and Linux
  tasks are pinned to CPU 0 for that reason; only marked kernel workers run on
  APs.  Running arbitrary user-mode I/O concurrently on APs is not supported.
* **Kernel-thread preemption is cooperative.**  A kernel thread that never
  calls `schedule` cannot be preempted by the timer (the timer sets
  `need_resched` but does not switch kernel contexts), because the kernel
  stacks and driver state are not yet fully reentrant.
* **AP boot stacks are leaked.**  Each AP's 8 KiB boot stack doubles as its
  idle task's kernel stack and is never returned to the PMM.
* **AP/trampoline assumptions are QEMU-tested only.**  The AP trampoline is
  copied to physical `0x8000`, assumes A20 can be enabled through port `0x92`,
  and assumes the firmware leaves the APs in the wait-for-SIPI state.  No
  physical x86_64 machine has been tested; firmware that parks APs differently
  (or requires a different INIT/SIPI timeout) is out of scope for this M1.
* **TLB shootdown is IPI-based and bounded.**  It waits at most 200 ms; a CPU
  that fails to acknowledge is reported and the reaper still proceeds (best
  effort).  A stuck CPU can therefore leave a stale stack mapping.
* **No SMP performance claim.**  `bench` demonstrates distribution, not
  speedup; no before/after multi-core benchmark has been recorded.
* **The shell's `cpuinfo` status text is stale.** `cpuinfo` prints
  `cpus: N (ACPI MADT)` (correct, from `acpi::cpu_count()`) but its trailing
  string still says `scheduler online: 1 BSP`; `kernel/src/shell.rs` was
  outside this task's file scope.  The authoritative online count is the boot
  line `scheduler: ... N CPU(s) online` and the per-CPU `smp: t=` lines
  checked by `tests/smp/smp_test.py`.  Similarly, `README.md`,
  `docs/HARDWARE.md` and the other files listed as stale in `AGENTS.md` were
  not updated here.

---

## 7. References

* Intel SDM Volume 3: *Advanced Programmable Interrupt Controller (APIC)*,
  Local APIC timer, ICR delivery modes, INIT/STARTUP IPI (MP initialisation),
  `IA32_APIC_BASE`, `IA32_GS_BASE`.
* ACPI 6.x, *Multiple APIC Description Table (MADT)*: processor local APIC,
  x2APIC, IOAPIC and LAPIC address-override entries.
* Intel MP Specification 1.4, `INIT-SIPI-SIPI` sequence and the 1 MiB
  real-mode trampoline constraints.
* OSDev Wiki, "Symmetric Multiprocessing" (AP trampoline, SIPI vector, A20).
* Linux `arch/x86/kernel/acpi/boot.c`, `arch/x86/kernel/apic/`, and the
  `trampoline_64.S` pattern: copy the trampoline below 1 MiB, use a temporary
  GDT, then enter long mode with the kernel page tables.
* SerenityOS `Kernel/Arch/x86_64/SMP.cpp` for the per-CPU TSS/idle pattern.
