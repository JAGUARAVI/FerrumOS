> **Historical design note:** current behavior is in `docs/LINUX_ABI.md`,
> `docs/SYSCALL_ABI.md` and the code. This file records the original design and
> may describe work that has since landed or changed.

# Low-address Linux loader and the 4..16 MiB plan

This document is the concrete, no-virtualization, no-relocation plan for
loading a Linux `ET_EXEC` image at **0x400000** on FerrumOS, where the kernel
itself is linked at **0x100000**.

It deliberately does not modify any existing kernel file. The lead can apply
the steps below; the host-checkable parts are in
`kernel/src/linux_abi/layout.rs` and `compat/kernel_layout_check.py`.

---

## 1. The conflict, measured

The kernel is linked at 1 MiB (`kernel/linker.ld`) and has no higher-half
mapping for its own text. Before the low-memory change, the built kernel
(2026-11-21, after the ATA/diskfs/network additions) reported:

```
__kernel_start = 0x100000
__bss_end      = 0x4ff000   (5140 KiB)
__stack_top    = 0x57f000   (5652 KiB)
```

That overlapped a Linux image at 0x400000. The lead then applied this plan's
8 GiB bitmap + 8 GiB `PDS` + 4..16 MiB reservation; the same checker now
reports:

```
__bss_end      = 0x312000   (3144 KiB)
__stack_top    = 0x392000   (3656 KiB)
fits below 4 MiB: True
spare below 4 MiB: 440 KiB
physical 4..16 MiB reserved: True
```

The physical low-memory overlap is therefore solved; the **virtual** conflict
remains until the Linux-task PML4 exists. A normal Linux static executable
linked at 0x400000 has its first `PT_LOAD` at `0x400000`; the fixture in this
directory:

```
LOAD off=0x000000 vaddr=0x400000 filesz=0x001070 memsz=0x001070 R E
entry 0x4000b0, AT_PHDR 0x400040
```

The existing `kernel/src/elf.rs` still rejects it because it requires every
`p_vaddr >= USER_BASE + 0x1000` (`USER_BASE = 1 TiB`) and only loads
`ET_EXEC` into the native window. The plan below gives the Linux task a
private PML4 without moving the kernel or relocating the ELF.

---

## 2. Why not just relocate the ELF?

`ET_EXEC` is not relocatable. A static Linux binary at 0x400000 contains
absolute addresses, PLT/GOT entries and `R_X86_64_*` relocations resolved for
that base. Moving it requires either rebuilding it as PIE or implementing a
full relocation engine; the latter is not a loader, it is a dynamic linker.

* The **fixture** could be linked at 16 MiB to dodge the kernel, but then it
  would not test the 0x400000 contract at all.
* A **static glibc hello** can be linked with `-no-pie -Ttext-segment=...`
  at a higher address for early staging; that is a useful workaround for
  bring-up, not a solution for distro binaries or Firefox.
* **Firefox is PIE** (`ET_DYN`) and can be loaded at a high bias; its
  `libxul.so` is 181.6 MiB of PT_LOAD span and cannot fit 4..16 MiB anyway.
  The low window is for the 0x400000 proof and for ordinary `ET_EXEC` Linux
  programs, not for libxul.

The plan keeps the kernel at 1 MiB, keeps the fixture at 0x400000, and gives
the Linux task a private PML4 whose low 4..16 MiB is user space.

---

## 3. Step 1: shrink the PMM bitmap (8 GiB, or 16 GiB with PDS shrink)

`kernel/src/pmm.rs` now contains:

```rust
pub const MAX_PHYS: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_PAGES: usize = (MAX_PHYS / PAGE) as usize;
const WORDS: usize = MAX_PAGES / 64;
static mut BITMAP: [u64; WORDS] = [0; WORDS];
```

and `kernel/src/vmm.rs`:

```rust
pub const PHYS_MAX: u64 = 8 * 1024 * 1024 * 1024;
static mut PDS: [PageTable; 8] = ...;
for i in 0..8 { ... }   // 8 GiB identity map
```

The bitmap is one bit per 4 KiB page:

| physical cap | pages | bitmap bytes |
|-------------:|------:|-------------:|
| 64 GiB | 16,777,216 | 2,097,152 (2 MiB) |
| 16 GiB | 4,194,304 | 524,288 (512 KiB) |
| 8 GiB | 2,097,152 | 262,144 (256 KiB) |

**Status: applied by the lead during this run.** The 8 GiB cap removes 1.75 MiB
of bitmap and the 8 GiB `PDS` removes another 224 KiB. The measured result:

```
current __bss_end:            0x312000
current __stack_top:          0x392000
current fits below 4 MiB:     True
spare below 4 MiB:            440 KiB
```

The 16 GiB-only variant was not reliable: across consecutive builds during
this work it was 16 KiB over, then 20 KiB over, then 4 KiB spare, because the
ATA/diskfs/network/browser code kept growing `.bss`. The 8 GiB + 8 GiB `PDS`
variant has enough headroom to absorb ordinary changes, but it is still a
budget. **Treat 4 MiB as a hard, tested invariant.** A linker
`ASSERT(__kernel_end <= 0x400000, "...")` would make a future static array
fail the build rather than the boot; that assert is not added yet.

`compat/kernel_layout_check.py` computes the numbers from the real symbols.
The exact projection depends on whatever other modules are linked; the script
is the authority.

Consequences to state honestly:

* physical memory above 8 GiB is ignored by the PMM (the identity map is 8 GiB
  too; `vmm::PHYS_MAX` matches);
* the 8 MiB kernel reservation (`bi.kernel_phys + max(kernel_size, 8 MiB)`)
  still covers 1..9 MiB; that is fine, but it means 4..9 MiB is already
  reserved even before the Linux hole;
* the smaller identity map means device MMIO above 8 GiB must be mapped
  explicitly if such a device is ever used;
* a future feature addition can still blow the 4 MiB budget; re-run the
  checker and add the linker assert.

---

## 4. Step 2: reserve physical 4..16 MiB

The Linux PML4 maps user virtual 4..16 MiB with 4 KiB PTEs. Those PTEs point
to **physical pages allocated elsewhere** (>=16 MiB). The kernel, while
running with a Linux CR3, accesses physical memory through the identity map.
If a kernel object or a user page lived at physical 4..16 MiB, then:

* the supervisor identity mapping for 4..16 MiB is absent (it is user space
  in the Linux PML4), so a kernel dereference of that physical page faults;
* or the page would be user-accessible at 4..16 MiB and kernel-accessible at
  the same physical address, which is the wrong security boundary.

Therefore reserve the whole range **inside `pmm::init`**, before any
allocation (especially before `heap::init` and before any `mmap`/page-table
allocation). **Status: applied** at `kernel/src/pmm.rs:104`:

```rust
// after the existing low-1MiB and kernel-window reservations:
reserve_range(0x0040_0000, 0x0100_0000); // 4..16 MiB
```

`compat/kernel_layout_check.py` reports
`physical_hole_4_16m_reserved_in_pmm: true`.

Important ordering details, preserved for review:

* `pmm::init` reserves `[kernel_phys, kernel_phys + max(size, 8 MiB))`
  = 1..9 MiB, so 4..9 MiB was already unavailable; the explicit call covers
  9..16 MiB and documents the intent.
* Do it **inside `pmm::init`**, not after `heap::init`: the heap, scheduler
  tables and page tables allocate early, and any page in 9..16 MiB allocated
  before the reservation is a latent fault under a Linux CR3.
* `pmm::alloc_contig` scans the same bitmap, so it also respects the
  reservation.
* `pmm::free_page` must never be called on a reserved page; the existing
  allocator has no refcounts, so do not free the hole.

`compat/kernel_layout_check.py` currently reports
`physical_hole_4_16m_reserved_in_pmm: false`; after the lead's change it
should report true.

---

## 5. Step 3: build the Linux-task PML4

Do **not** copy `kernel_pml4()` blindly. The kernel's PML4[0] is a 64 GiB
identity map built from 2 MiB huge pages, including a huge page covering
4..16 MiB. `vmm::map_page` refuses to split a huge page (it returns false),
so mapping a 4 KiB user page at 0x400000 in that tree is impossible without
splitting.

Build a fresh root:

```
linux_pml4 = pmm::alloc_zeroed_page()          // PML4

PML4[0]   -> new PDPT
PDPT[0]   -> new PD

PD[0]     = 0x000000 | PRESENT|WRITE|HUGE        // 0..2 MiB, supervisor,
                                                 // executable (kernel text at 1 MiB)
PD[1]     = 0x200000 | PRESENT|WRITE|HUGE|NX     // 2..4 MiB, BSS/stack, NX
PD[2..8]  -> four new PTs, initially empty      // 4..16 MiB, user window
PD[8..512]= 16 MiB + i*2 MiB | PRESENT|WRITE|HUGE|NX   // 16 MiB..1 GiB

PDPT[1..64] = 1 GiB + i*1 GiB | PRESENT|WRITE|HUGE|NX  // 1..64 GiB
PDPT[64..512] = 0                                       // above 64 GiB unmapped

PML4[256] = kernel_pml4[256]                    // kernel high-half stacks
PML4[254] = 0 (allocate on demand for high mmap)
PML4[255] = 0 (allocate on demand for stack/vDSO)
```

This matches `layout::LOW_PML4_PLAN`:

| range | mapping | flags |
|-------|---------|-------|
| 0..4 MiB | 2 x 2 MiB huge | supervisor, PD[0] executable, PD[1] NX |
| 4..16 MiB | private 4 KiB PTs | user, per-PTE RW/NX |
| 16 MiB..1 GiB | 2 MiB huge | supervisor, NX |
| 1..64 GiB | 1 GiB huge | supervisor, NX |
| 64 GiB..512 GiB | absent | — |
| PML4[254], [255] | high user mmap/stack/vDSO | user 4 KiB |
| PML4[256] | kernel stacks | copied supervisor |

### 5.1 Why PD[0] must be executable

The kernel text starts at 0x100000, inside PD[0] (0..2 MiB). If PD[0] is NX,
the first instruction fetch after switching to the Linux CR3 faults. PD[1]
(2..4 MiB) contains `.bss`, static page tables and the boot stack, so NX is
safe there. Verify with `nm` that no executable section extends past 2 MiB;
the current `.text` ends around 1.13 MiB.

If the kernel grows text above 2 MiB, split PD[1] into 4 KiB pages or move the
boundary. The layout checker only checks `__kernel_end`; also check the
`.text` end (`readelf -SW`) when this plan is applied.

### 5.2 Device and framebuffer mappings

The PML4[0] supervisor identity map covers physical MMIO below 64 GiB
(framebuffer, e1000 BARs, ACPI tables) as long as it is below 64 GiB. If the
kernel maps a device above 64 GiB in its own PML4 (the console code does this
for a framebuffer above 64 GiB), copy that mapping into the Linux PML4 too,
as supervisor. Otherwise a printk/console write while a Linux task is running
faults. The same applies to any future LAPIC/IOAPIC/PCI BAR mapping above
64 GiB.

### 5.3 Do not copy PML4[0] itself

Copying the kernel PML4[0] entry would share the PDPT/PD containing the huge
page over 4..16 MiB. The private PTs must be installed in a **new** PD under
the Linux PML4. PML4[256] (kernel stacks) and any high device entries can be
copied; the low identity map must be rebuilt as above.

### 5.4 Freeing

`user::destroy_address_space` currently frees only PML4[2] and PML4[4] (the
native user image and framebuffer trees). It must not be used for a Linux
task. A Linux destructor must:

* walk PML4[0]'s PD[2..8] and free the user leaf pages and the PTs;
* walk PML4[254]/[255], free user leaves and intermediate tables;
* free the Linux PDPT/PD;
* **not** free the supervisor huge mappings, the kernel PML4[256] tree, or
  the reserved physical hole;
* free the PML4 root.

The existing `destroy_address_space` would leak the Linux trees or free
kernel-owned pages depending on how it is called. Write a separate function.

---

## 6. Step 4: map the image and stack

### 6.1 Image

For each `PT_LOAD` of the validated `ElfImage`:

1. round `p_vaddr` down and `p_vaddr + p_memsz` up to 4 KiB;
2. allocate a zeroed physical page for each page;
3. map it at the user VA with `PRESENT|USER`, adding `WRITE` for `PF_W` and
   clearing `NX` for `PF_X`;
4. copy `p_filesz` bytes from the rootfs file at `p_offset + delta`;
5. zero the rest up to `p_memsz`.

The low fixture has one real PT_LOAD at 0x400000 with `p_filesz=0x1070`,
`p_memsz=0x1070`, so it maps 0x400000..0x401000 (one page) plus the partial
second page? 0x1070 spans 0x400000..0x401070, so two pages: 0x400000 and
0x401000. The second page is mostly zero. `AT_PHDR=0x400040` is in the first
page.

`brk` starts at `align_up(image_end, 16)` (Linux uses the end of the last
`PT_LOAD`, page-rounded for the brk base). The current `elf::Loaded.brk` is
the page-rounded image end; reuse the concept.

Do not use the native `elf::load`: it rejects `p_vaddr < USER_BASE + 0x1000`,
has a 16 MiB image cap, rejects `ET_DYN`, and maps into the native layout.

### 6.2 Stack

The plan puts the Linux stack at:

```
LINUX_STACK_TOP    = 0x0000_7fff_ffff_f000
LINUX_STACK_SIZE   = 8 MiB
LINUX_STACK_BOTTOM = 0x0000_7fff_ff80_0000
```

Map 8 MiB of user pages at the top, leave one guard page below unmapped, and
build `argc/argv/envp/auxv` with `auxv::build_initial_stack` (or the equivalent
kernel-side writer). `%rsp` at entry is 16-byte aligned and points at `argc`.

The stack address is in PML4[255]. It does not collide with the kernel's
PML4[256] (high-half kernel stacks) or PML4[0] (low identity). It does collide
with the native `USER_BASE` region only if you mistakenly use the native
copier; do not.

### 6.3 High mmap and vDSO

* mmap top: `LINUX_MMAP_TOP = 0x0000_7fff_0000_0000`;
* mmap base: `0x0000_7f00_0000_0000` (PML4[254]);
* vDSO: `0x0000_7fff_fffe_0000`, one or two pages below the stack, user RX;
* vsyscall: `0xffff_ffff_ff60_0000`, not mapped (PML4[511], canonical high).

These are in `layout::LOW_STATIC_PLAN`. A general Linux task can allocate
downward from `mmap_top`, subject to `mmap_min_addr` and collisions. Firefox's
PIE base will be chosen in this high region; libxul's 181.6 MiB span needs
~45,000 4 KiB pages (or 2 MiB huge pages) and must not run into the stack.

---

## 7. Step 5: switch CR3 and survive interrupts

The scheduler currently switches `CR3` when `Task.pml4` differs. A Linux task
gets its Linux PML4; a native task gets the kernel/native PML4. Requirements:

* PML4[256] must point at the kernel stack tree, or an interrupt from ring 3
  takes a page fault on the kernel stack.
* `TSS.rsp0` must be updated to the Linux task's kernel stack on switch, as
  the scheduler already does for native tasks.
* The kernel's own code/data/stack must be mapped in the Linux PML4:
  `<4 MiB` (code/data/bss/boot stack) and `>=16 MiB` (heap/PMM pages and
  kernel stacks). This is exactly the plan above.
* Device MMIO below 64 GiB is in the supervisor identity map; above 64 GiB,
  copy the kernel mapping.
* On return to user, `swapgs` restores the user GS base; the FS base must be
  loaded from `Task.fs_base` (see the design doc §3). Do not leave a kernel
  FS base in the MSR when entering a Linux task.

### 7.1 SMEP/SMAP

SMEP prevents ring 0 from executing user pages. SMAP prevents implicit
supervisor access to user pages. The kernel's existing user-copy path walks
the page tables and copies through the **identity-mapped physical page**,
which is supervisor, so SMAP is not bypassed; that is the right pattern for
the Linux layer too. Do not "fix" SMAP by clearing CR4.SMAP while a Linux task
runs.

If a kernel access to a user VA is needed (for example reading `argv`), use a
`copy_from_user` walk that checks U/S and uses `stac`/`clac` correctly, or
copy through the physical address. The existing `user::read_user` uses the
identity map, but its range check is `USER_BASE..USER_LIMIT`; the Linux
version needs a per-task range and must accept 0x400000/high stack.

---

## 8. Step 6: boot-time self-checks

Add to the Linux initialization (before the first Linux task):

1. `layout::validate_kernel_layout(__kernel_end, __stack_top)` passes.
2. `layout::LOW_PML4_PLAN.is_consistent()` passes.
3. `pmm_hole()` bits are all set in the PMM bitmap (add a `pmm::is_reserved`
   helper; do not expose the bitmap).
4. The Linux PML4 self-test maps a scratch page at 0x400000, writes/reads it
   from user mode, and unmaps it, or a host test exercises the same math.
5. The fixture at 0x400000 runs and exits 0 **on FerrumOS**; until then, no
   claim.

The host checks in this tree cover 1, 2 and the arithmetic of 3, but not the
actual kernel boot. The boot proof is the lead's integration.

---

## 9. Pitfalls checklist

| pitfall | why it bites | mitigation |
|---------|--------------|------------|
| `vmm::map_page` on the kernel PML4 at 0x400000 | refuses to split the 2 MiB huge page | build a fresh Linux PML4; never map into kernel PML4[0] |
| `new_address_space()` copies all 512 entries | shares the huge 4..16 MiB mapping and the native user tree | Linux constructor copies only PML4[256] (and high device entries), builds PML4[0] fresh |
| `user::copy_to_user` hard-limits `USER_BASE..USER_LIMIT` | rejects 0x400000 and the high stack | per-task user-range descriptor / Linux copier |
| `sys_mmap` ignores the address | `ld.so` cannot place libraries | implement hint/FIXED/arbitrary VA |
| `sys_mmap` is anonymous-only | shared libraries/memfd cannot be mapped | file-backed mmap or read-into-anon fallback |
| `brk` capped at 16 MiB | glibc malloc fails for large allocations | general brk or force malloc to mmap; high mmap |
| PMM allocates 9..16 MiB before reservation | kernel faults under Linux CR3 | reserve inside `pmm::init`, before heap |
| kernel accesses physical 4..16 MiB | unmapped/user in Linux CR3 | reservation + identity-map discipline |
| kernel text above 2 MiB / PD[0] NX | first instruction fetch faults | check `.text` end; PD[0] executable |
| framebuffer above 64 GiB not copied | console write faults while Linux task runs | copy device mappings as supervisor |
| PML4[256] missing | interrupt/exception on kernel stack faults | copy the kernel stack tree |
| TSS.rsp0 stale | interrupts use the wrong kernel stack | scheduler already updates it; keep doing so |
| FS base not per-task | threads see each other's TLS, canary corruption | save/restore `IA32_FS_BASE` |
| `arch_prctl(ARCH_SET_GS)` writes `GS_BASE` | user gets kernel GS pointer after `swapgs` | write `KERNEL_GS_BASE` for user GS |
| CR3 switch without TLB flush/PCID | stale mappings | existing code reloads CR3; no PCID needed |
| destroy frees supervisor huge pages | PMM corruption | separate Linux destructor |
| `fork` without COW refcounts | double free / shared mutable pages | deep copy first, COW later |
| `execve` maps a new PML4 but old stack remains | leaks and stale pointers | replace address space and stack atomically |
| signal frame below guard | user stack overflow corrupts memory | check stack limits, build `rt_sigframe` safely |
| vDSO advertised but invalid | glibc jumps into garbage | ship valid DSO or `AT_SYSINFO_EHDR=0` |

---

## 10. Alternatives considered

### 10.1 KPTI with the kernel left at 0x400000 overlap

A separate user PML4 (KPTI) could map the user ELF at 0x400000 and a separate
kernel PML4 could map the kernel's BSS at 0x400000, switching CR3 on every
entry/exit. That removes the *virtual* conflict without shrinking the bitmap,
but:

* it is a much larger security change (entry trampoline, PCID, per-task user
  and kernel roots, TLB management);
* the kernel's physical 4..16 MiB pages still need to be reserved or they
  could be handed to users;
* `phys_to_virt` and the shared identity map assumptions become more complex;
* it does not solve the 64 MiB native user window, file-backed mmap, or any
  other Firefox blocker.

The 8–16 GiB bitmap + 4..16 MiB hole is smaller, easier to review, and gives
a cleaner low-memory budget. KPTI remains a good later hardening step for
Meltdown, but it is not the first integration.

### 10.2 Move the kernel high

Linking the kernel at a higher-half address (for example
`0xFFFF_FFFF_8000_0000`) would free the low 4 MiB for Linux and is the
conventional x86_64 design. It requires changing the linker script, both
bootloaders' jump target, `phys_to_virt`, the identity map, every static
address assumption and the boot stack. It is a large, risky change and is
outside this foundation. The bitmap/PDS reduction is a much smaller step.

### 10.3 Link the test binaries high

For static glibc bring-up, link test programs at, say, 16 MiB with
`-no-pie -Ttext-segment=0x1000000` to avoid the kernel. This is useful for
staging and does not require the low window. It does not help distro
`ET_EXEC` binaries or the 0x400000 fixture; keep both paths tested.

### 10.4 Relocate the fixture / use PIE

Rebuild the fixture as PIE at a high base. That proves the dynamic/relocation
path, not the fixed 0x400000 `ET_EXEC` path, which is the compatibility
requirement and the hard case. Keep the 0x400000 fixture.

---

## 11. What the host checks prove

* `compat/build-fixture.sh` produces an ELF64 `ET_EXEC` at 0x400000, with
  `AT_PHDR` inside the first `PT_LOAD`, no dynamic section, and the host Linux
  kernel runs it to exit 0. This is a valid Linux binary, not a FerrumOS run.
* `compat/hosttest.rs` validates that exact file with `LoadPolicy::
  FERRUM_LOW_WINDOW`, checks entry/load range/AT_PHDR, and checks the PML4
  index arithmetic (`pml4_index(0x400000)=0`, `pd_index=2`,
  `pml4_index(0x7fff...)=255`).
* `compat/kernel_layout_check.py` reads the real built kernel and, after the
  lead's integration, shows `__bss_end=0x312000`, `__stack_top=0x392000`,
  `fits below 4 MiB: True`, 440 KiB spare, and
  `physical_hole_4_16m_reserved_in_pmm: True`. The compile also proves the
  new `linux_abi` module is accepted by the real kernel build.
* It does **not** prove a kernel can switch to a Linux PML4, run the fixture,
  or handle an interrupt. That requires the lead's kernel integration and a
  real FerrumOS boot.
