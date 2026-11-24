# FerrumOS performance architecture: research and target design

Status: **research and target design. No kernel code is changed by this
document.**  It is based on a read-only review of the live tree plus the
measured results already recorded in `docs/PERFORMANCE.md`,
`docs/ABI_PERFORMANCE.md`, `docs/NATIVE_API_PERF.md`, `docs/PAGE_CACHE.md`,
`docs/DEMAND_PAGING.md`, `docs/PIPE_WAITQ.md` and `docs/SMP.md`.

Labels used below:

* **[M]** measured and recorded in this tree;
* **[I]** inferred from code structure (no matching measurement yet);
* **[T]** a target or design goal, never a measurement.

The host used for this review has **no `/dev/kvm`**, so every local number is
QEMU TCG guest time.  TCG is useful for same-boot A/B ratios and correctness,
not for absolute performance.  Any claim about real silicon must be
re-measured on hardware (see §6).

---

## 0. Verdict

FerrumOS is a competent single-core operating system with deliberately
bounded M1 tables.  Its performance ceiling is **structural, not
micro-architectural**:

1. **All ring-3 work runs on the BSP.**  The other APs are idle for
   applications.  On the target 8-core/16-thread laptop this leaves most of
   the machine unused (`docs/SMP.md`; `sched.rs:1369-1371`).
2. **Filesystem, network and pipe I/O is synchronous and frequently holds a
   global IRQ-disabling spinlock across the device wait.**  A single ATA/FFS2
   operation can mask interrupts for milliseconds and stall every task
   (`mount.rs:1191-1215`, `net.rs:507-533`, `pipe.rs:158`).  Worse, FFS2
   commits a full COW transaction **per `write(2)`**; recorded commit latency
   is 2-174 ms, and a native 64 KiB write is 32 separate 2 KiB commits
   (`ffs2.rs:492-517`, `syscall.rs:814-829`, `docs/FFS2_DEFAULT.md:193`).
   That is the difference between a file API and a durable-transaction API.
3. **Capacity is enforced by static tables with linear scans.**  1,024 VFS
   nodes, 64 sockets, 16 epoll entries, 64 futex waiters, 128 tasks, 8 PTYs,
   32 MiB of page cache.  Real applications hit these limits long before the
   CPU does.
4. **The VM model is split and partly eager.**  Native tasks have a 64 MiB
   address window and never fault a page; Linux tasks are demand-paged.  The
   32 MiB page cache is smaller than a single `libxul.so`, so large-app
   startup re-reads hundreds of MiB.
5. **Waiting is polling.**  Most blocking objects wake on a 2 ms or 10 ms
   timer, `clock_gettime` has 1 ms resolution, there is no Linux vDSO, and
   every syscall/context switch scans 384 itimer slots even when no timer is
   armed.  Interactive latency is therefore bounded below by timer ticks, not
   by the CPU.

The target is a **monolithic, preemptible, SMP-first kernel with one core
object model and two syscall personalities**.  Native and Linux ABIs share
the same process, address-space, file, page-cache, block, network and wait
objects; Linux is a translation layer, native is the low-overhead path.  The
target keeps the good parts of the current design (identity map, 4-level
paging, software PTE ownership bits, FFS2 COW, lazy FPU, per-CPU GS state)
and replaces the parts that cap performance.

The order matters: **measure and take cheap wins first, then SMP, then the VM
and page cache, then async I/O, then graphics.**  Doing the VM rewrite before
SMP would leave the same single-core ceiling; doing SMP before the locking
audit would expose data races.

### 0.1 The ten highest-leverage changes

| # | Change | Why it dominates | Phase |
|---|---|---|---|
| 1 | Run ring-3 tasks on all CPUs with per-CPU run queues and per-CPU entry state | 15 of 16 threads are idle today; every application is single-core | 1 |
| 2 | FFS2 writeback: one commit per fsync/interval, not per `write`; remove driver flush-per-write and per-sector transfer fallbacks | 2-174 ms per commit; a native 64 KiB write is 32 commits (0.1-4 s) | 0-1 |
| 3 | Dynamic VFS + page cache v2 (hashed dentry/inode, 25-50% RAM, writeback, fault-around) | 1,024-node cap and 32 MiB cache are failure points for Firefox/GTK | 0-2 |
| 4 | Event-driven waits + epoll ready list + hrtimers + Linux vDSO | Replaces 2 ms/10 ms polling and 1 ms clocks; the pipe A/B already proves 11.5x | 0-1 |
| 5 | Unified demand-paged VM for native (VMA, lazy ELF/stack/brk, COW) | Native 32 MiB `mmap` is ~250-450 M TCG cycles and commits all memory at call time | 2 |
| 6 | Per-CPU page allocator + `struct page`/rmap + THP/huge zero page | Removes global PMM/page-ref locks; enables reclaim and huge-page TLB coverage | 2 |
| 7 | Async block/network I/O (blk-mq, MSI-X, NVMe MQ, AHCI NCQ, NAPI) | One synchronous polled command at a time; ~100 KiB/s IDE in the recorded Firefox run | 3 |
| 8 | Real TCP send queue, multi-queue NICs, zero-copy/batching | 8 KiB window, one unacked segment, 32 descriptors, 3 copies per frame | 3 |
| 9 | Damage-based presentation, WC framebuffer, DRM page flip, shared buffers | Full-frame blits and per-pixel compositor loops cap UI frame rate | 4 |
| 10 | Cheap per-call fixes: timer-scan gating, vDSO PA cache, no kstack unmap, `memcmp` SIMD, priority decay | Every syscall/switch pays them today; days of work, measurable A/B | 0 |

The rest of this document explains the evidence, the target design and the
migration gates behind those ten items.

---

## 1. What the current architecture actually is

| Area | Current implementation | Key evidence |
|---|---|---|
| User CPUs | Ring-3 native and Linux tasks pinned to CPU 0; 4 APs maximum, 5 CPUs online; APs run only kernel threads | `sched.rs:1369-1371`, `docs/SMP.md` |
| Run queue | One global 32-priority FIFO bitmap for all CPUs; `SchedLock` disables IRQs | `sched.rs:304-306,313-351,721-777` |
| Tasks | 128 static slots, 64 KiB kernel stack each, linear slot/stack allocation | `sched.rs:14,302,1085-1103`, `vmm.rs:99` |
| Preemption | User frames only; kernel mode sets `need_resched` but does not switch; `preempt_point` has no reachable caller | `sched.rs:952-956,1068-1081` |
| Syscall entry | Native v2 `syscall`/`sysret`; legacy `int 0x80`; Linux `syscall`; no Linux vDSO | `linux.rs:344-415`, `isr.s:99-167`, `linux.rs:919` |
| Native VM | Fixed 1 TiB + 64 MiB window; eager `mmap`, eager ELF, 2 MiB stack; no fault path | `user.rs:10-16,148-177`; `syscall.rs:2233-2248` |
| Linux VM | Private PML4; demand anon; eager ELF/stack/brk; per-mm VMA vector behind one global lock | `linux.rs:444-548,2426-2454` |
| PTE ownership | `SHARED`, `COW`, `REF` (bits 9-11) and `CACHE` (bit 52); sparse 128 Ki page-ref hash | `vmm.rs:20-39`, `pageref.rs:16-34` |
| PMM | Buddy orders 0..24 + per-CPU order-0 caches; exact allocation bitmap; 64 GiB ceiling; 256 MiB contiguous cap | `pmm.rs`, `docs/PMM.md` |
| Heap | Eight slab classes, one global lock; 2 MiB-aligned physically contiguous huge allocations; 64 trackers | `heap.rs:10-25,56,200-265` |
| VFS | 1,024 static `Node`s on the heap; linear `alloc_node`, `cache_find`, `find_child`; no lock (BSP assumption) | `vfs.rs:21,269-283,840-865` |
| Page cache | 16 Ki hash slots, 8,192 pages (32 MiB), full-table LRU scan, 3-page readahead, no writeback thread | `vfs.rs:2820-2841,2898-2901,3011-3029` |
| Filesystems | FFS2 COW with checksums; one metadata commit per `write` syscall; no journal/writeback | `ffs2.rs:492-517`, `docs/FFS2_DEFAULT.md:193` |
| Block layer | Polled, synchronous; ATA PIO (8 sectors), AHCI up to one page, NVMe one sector per command, virtio up to 64 KiB | `block.rs:270-376`, `ata.rs:328`, `ahci.rs:1200`, `nvme.rs:1398` |
| Network | One global `NET_LOCK`; e1000/virtio-net polled; 32-entry rings; 3 copies/frame; TCP 8 KiB window, one unacked segment | `net.rs:13-21,143-176,2808-2933` |
| IPC | Pipe wait queues (good) but global lock and byte-at-a-time copies; AF_UNIX one reader/writer waiter and 2 ms polling | `pipe.rs:158,245-280`, `unix_socket.rs:748` |
| epoll | 32 objects × 16 entries; every wait rescans all entries and sleeps 2 ms; no ready list | `linux.rs:10740-10741,11463-11506` |
| futex | Global 64-entry array, linear scan, no lock | `linux.rs:18027-18195` |
| Timers | 1 kHz PIT/LAPIC; 1 ms `clock_gettime`; nanosleep chunks of 10 ms; `sleep_ms` reduces priority permanently | `pit.rs:7-29`, `linux.rs:15271-15282`, `sched.rs:996-998` |
| Framebuffer | Kernel identity map is write-back; user FB mapping is write-back; DRM buffers cached; full-frame browser blit | `console.rs:190-221`, `user.rs:288-304`, `user/browser/gfx.rs:712-726` |
| Limits | 128 tasks, 1,024 VFS nodes, 64 sockets, 128 pipes, 8 PTYs, 32 epoll objects, 16 epoll entries, 64 futex waiters, 256 memfds, 16 io_uring rings, 32 MiB cache | see Appendix A |

---

## 1.1 Measured baseline used throughout

These are the only numbers this document treats as measured.  All are QEMU
TCG guest time from the checked-in logs unless a different environment is
named.

| Measurement | Value | Source |
|---|---|---|
| Native v2 `syscall` getpid | 0.6-1.6k TCG cycles (session-dependent) | `docs/ABI_PERFORMANCE.md:250-252,475-499` |
| Native lean `int 0x80` getpid | ~5.6k TCG cycles | same |
| Native vDSO getpid | ~28.5 TCG cycles | same |
| Linux `clock_gettime` | ~975 TCG cycles | `docs/ABI_PERFORMANCE.md:475-499` |
| Context switch (lazy FPU) | ~4.5k TCG cycles | `tests/perf/results/ctxc2-opt/summary.md` |
| 1-byte pipe ping-pong | 174 us (waitq) vs 2004 us (legacy) | `docs/PIPE_WAITQ.md` |
| 4 MiB pipe stream | 8.6 MiB/s vs 1.95 MiB/s | `docs/PIPE_WAITQ.md` |
| Native 32 MiB `mmap` | ~252-450 M TCG cycles | `docs/ABI_PERFORMANCE.md:481-482` |
| FFS2 single commit | 2-174 ms | `build/*.log`, `docs/FFS2_KERNEL.md:441` |
| IDE PIO sequential | ~100 KiB/s in the Firefox/Vulkan run | `docs/VULKAN.md:166-174` |
| Page cache capacity/eviction | 8,192 pages; 2,397 evictions for a 34 MiB read | `docs/PAGE_CACHE.md:290-321` |
| Firefox startup syscall mix | futex 4,427, mmap 2,237, mprotect 1,810, poll 2,167, openat 1,588 | `docs/LINUX_ABI.md:1010-1016` |

Everything else is marked [I] or [T].

---

## 2. The five structural ceilings

Sections 2.1-2.5 are the five kernel-level ceilings.  2.6 traces their
application-visible cost and 2.7 explains why maintaining two ABIs amplifies
them rather than relieving them.

### 2.1 One core for user space

Every native and Linux task is created with `pinned_cpu = 0`
(`sched.rs:1369-1371,1465`).  The shell is pinned too.  APs may only run
kernel stress workers.  The global run queue means even unpinning would
concentrate contention on one `SchedLock`.

Consequences:

* A parallel build, a multi-process browser, a database or a compile job uses
  **one core**.  The target laptop has 16 hardware threads; 15 are idle.
* A slow syscall on the BSP blocks every application, because kernel mode is
  not preemptible.  The Firefox headless stall in the polled ATA driver is a
  whole-system freeze, not a per-process stall.
* The 128-task cap is shared by processes and threads.  Firefox, GTK, a
  package build and a desktop can exhaust it.
* Every new thread allocates a 64 KiB kernel stack as 15 separately zeroed
  pages; there is no stack cache (`vmm.rs:695`, `sched.rs:1459`).
* `fork` walks every resident page, takes the global page-ref lock per leaf
  and copies the whole VMA vector under `VMA_LOCK` (`linux.rs:16783-16889`).
  `vfork`/`posix_spawn` sleeps the parent in 2 ms polls inside the syscall
  (`linux.rs:17097-17111`).

This is the single largest available win and the largest correctness risk.
"Make user tasks run on more CPUs" is not a scheduler tweak: VFS, console,
drivers, `linux.rs` and the syscall entry all contain BSP-only state.

### 2.2 I/O under IRQ-disabling global locks

`IrqSpinLock::lock` does `save_and_disable` (`sync.rs:23-33`).  It is used as
a *sleeping* lock around device I/O:

* `mount::read_at` takes `MOUNT_LOCK` and calls the filesystem, which submits
  a synchronous block read (`mount.rs:1191-1215`).  A 4 KiB FFS2 read can
  take milliseconds; interrupts are masked for the whole time.
* `mount::write_file_at` does the same for FFS2, which commits a COW
  transaction with barriers (`mount.rs:1290-1315`, `ffs2.rs:492-517`).
* `net::with_net` holds `NET_LOCK` while copying frames, computing checksums
  and spinning for TX completion (up to 10 ms e1000, 250 ms virtio)
  (`net.rs:507-533`, `e1000.rs:470-508`, `virtio_net.rs:319-350`).
* `pipe` holds one global `PIPE_LOCK` while copying data byte-by-byte
  (`pipe.rs:158,245-280`).  A 64 KiB transfer is 131,072 locked
  load/store iterations.

Because `block::poll_yield` checks whether interrupts are enabled and falls
back to `pause` when they are not (`block.rs:21-42`), an IRQ-off disk wait
cannot even `hlt`: it busy-spins with the timer masked.  This loses ticks,
inflates latency and makes the whole system dependent on one device
completion.

The syscall path has the same shape: the LSTAR entry starts with `cli` and
does not enable interrupts until `sysretq` (`linux.rs:356-415`).  A page
fault, an ATA read or an FFS2 commit inside a syscall therefore runs with
IF=0 and no `cond_resched`; serial, network and input interrupts are delayed
for the whole operation.  `handle_user_page_fault` also runs from the trap
gate with interrupts already cleared.  The page cache already demonstrates
the right pattern: it drops `PC_LOCK` before filling a page
(`vfs.rs:3140-3170`).  That model must become universal.

Other hot global locks with the same problem: `PIPE_LOCK` around byte copies
(`pipe.rs:158,245-280`), the global `pageref` hash per COW page
(`pageref.rs:34,89`), `VMA_LOCK` around every fault and `mprotect`
(`linux.rs:2453-2454`), and `SCHED_LOCK` across task teardown and fd-table
close (`sched.rs:1847-1917`).

### 2.3 Static capacity and linear scans

The kernel is full of fixed arrays sized for M1 tests, not applications:

| Resource | Limit | Scan/behavior |
|---|---:|---|
| Tasks/threads | 128 | linear slot scan, 32×256 queue removal |
| VFS nodes | 1,024 | `cache_find` scans all nodes per mounted path component; `find_child` walks siblings |
| Sockets | 64 | linear socket table, `MAX_BACKLOG=4` |
| Pipes | 128 | 8 read + 8 write waiters each |
| PTYs | 8 | |
| epoll | 32 objects × 16 entries | full rescan every wait |
| futex waiters | 64 global | linear scan on wait/wake/requeue |
| eventfd / timerfd | 8 / 8 | |
| memfd | 256 objects, 16 MiB each | linear object/page-map scans |
| io_uring | 16 rings, 64 files, 16 buffers | synchronous execution |
| inotify | 8 instances × 64 watches | |
| DRM | 16 GEM, 8 dumb buffers, 128 MiB | |
| Page cache | 32 MiB / 8,192 pages | full-table LRU scan |

A modern browser opens hundreds of files, creates dozens of threads and
shared-memory objects, watches hundreds of paths and keeps thousands of
epoll entries.  These limits are not "slow"; they are **failure points**.
Raising the constants alone is not the fix: the linear scans and global locks
get worse as the tables grow.  The fix is dynamic, hashed/indexed objects
with per-object locks and accounting.

Two Linux-ABI scans scale worse than the table sizes suggest:

* `getdents64` rebuilds the entire directory into a `Vec<Vec<u8>>` and stats
  every child on every call (`linux.rs:15091-15179`), so enumerating a
  10k-file directory is O(n²) in calls.
* `/proc/self/maps` is regenerated from offset on every 8 KiB read
  (`procfs.rs`/`Sink`), and `/proc/status` walks every page table and scans
  every VMA for RSS/VmSize (`linux.rs:386,5083`).  Firefox's startup does
  2,237 `mmap`s and 1,810 `mprotect`s (`docs/LINUX_ABI.md:1010-1016`); each
  `mprotect` rebuilds the VMA vector and calls `vma_find` per page.
* The page-ref hash is global and lock-serialized; every forked private page
  does a lookup/insert (`pageref.rs:34,89`), and table exhaustion fails
  `fork` with ENOMEM.

### 2.4 Split and eager VM, undersized cache

* Native apps cannot fault pages (`user.rs:148-177`; `syscall.rs:2233-2248`).
  A 32 MiB `mmap` costs ~250-450 M TCG cycles and zeroes every page.  The
  browser's 3.8 MiB static ELF is read into a heap `Vec` and copied into
  pages at every start.
* Native address space is 64 MiB, of which `brk` has ~28 MiB and `mmap` a
  32 MiB window; `mmap_next` only grows and never reuses holes.
* Native file I/O is chunked at 512 B for reads and 2 KiB for writes
  (`syscall.rs:781-829`), and each write chunk reaches the filesystem as a
  separate FFS2 commit.  A 64 KiB native write is 32 commits.
* Linux demand paging exists, but ELF segments, the 2 MiB initial stack,
  `brk` and `MAP_SHARED|MAP_ANONYMOUS` are eager; exec reads the whole ELF
  into a zeroed heap `Vec` first and maps 512 stack pages
  (`linux.rs:575-711`).
* Even a metadata-only lazy `mmap` loops every 4 KiB page to validate the
  range (`linux.rs:3293-3310`): a 64 GiB `PROT_NONE` reservation is 16.7M
  iterations with interrupts off.  `mprotect`/`mremap` similarly walk every
  page and take the global VMA lock (`linux.rs:3010-3045,3464-3472`).
* The page cache is 32 MiB, fixed, with a full-table LRU scan.  A single
  `libxul.so` is 181 MiB.  The recorded Vulkan run re-read 169-236 MB for a
  143 MB closure (`docs/VULKAN.md`); the cache thrashes rather than warms.
* There is no `struct page`, no rmap, no reclaim, no swap, no THP, no
  huge zero page, no fault-around, and the COW ref table caps shared pages
  at roughly 65 Ki (256 MiB) (`pageref.rs:16-23`).
* Page-cache insert does a 16 Ki-slot scan under `PC_LOCK`; `pc_find_pa`
  can scan 16 Ki slots on a hint miss; teardown and `munmap` walk PTEs and
  take the global PMM/page-ref locks per page.
* Linux `sendfile`/`splice` are 4 KiB stack-buffer copies, not page handoff
  (`linux.rs:7775-7876`), and file mappings fault one 4 KiB page at a time
  with no fault-around.

This is why the browser is the best stress case: it is a large, sparse,
file-backed, multi-process workload running on a kernel whose cache is
smaller than one of its libraries.

### 2.5 Polling, coarse time and per-call scans

* Every blocking object except pipes uses `block_ticks(2)` or
  `sleep_ms(2/5)` (`net.rs:5139`, `linux.rs:7300,11506,2203`, `pty.rs`).
  The pipe wait-queue A/B measured **174 us vs 2004 us** for a 1-byte
  ping-pong (`docs/PIPE_WAITQ.md`); the same pattern is missing everywhere
  else.
* `nanosleep` rounds to 1 ms and sleeps in **10 ms chunks**
  (`linux.rs:15271-15282`).  A 1 ms timer cannot be expressed.
* There is no Linux vDSO (`AT_SYSINFO_EHDR` is zero, `linux.rs:919`), so
  glibc `clock_gettime` traps, and the clock has 1 ms resolution.
* Every native syscall, Linux syscall return and context switch calls
  `drain_pty_events`, which scans 384 itimer slots plus 16 POSIX timers even
  when nothing is armed (`linux.rs:15876-15880`, `syscall.rs:381`,
  `sched.rs:839`, `linux.rs:19791-19792`).
* Every context switch rewrites the native vDSO page, including a page-table
  walk and `rtc::unix_ms()` (`linux.rs:333-342`, `user.rs:59-104`).
* `sleep_ms` decrements the task's priority permanently, so a process that
  sleeps often eventually outranks the shell (`sched.rs:996-998`).  `nice`
  is stored but unused (`sched.rs:124-128`); `sched_setaffinity` is a no-op.
* `wake_sleepers` scans all 128 tasks on every CPU on every tick
  (`sched.rs:1030-1053`), and the PIT handler polls USB, virtio-input and
  serial on every tick (`pit.rs:32-42`).
* Linux signals are delivered only at syscall return or a user fault
  (`linux.rs:21686`, `idt.rs:323`), never from the timer tick; a
  compute-bound process can ignore `SIGTERM` until its next syscall.
  `sigaltstack` is a no-op, `SA_ONSTACK` is ignored, and RT signals share a
  single pending bit (no siginfo queue) (`linux.rs:15653,16183,15910`).
  `set_robust_list` is a no-op, so robust-futex cleanup is absent.

The result is a latency floor of milliseconds on a machine whose CPU can
switch tasks in microseconds.

### 2.6 Application-visible cost: browser, desktop and presentation

Kernel microbenchmarks hide the largest user-visible costs.  The in-tree
browser and desktop add their own architectural limits:

* **The browser event loop blocks in `SYS_INPUT` with a 40 ms timeout**, so
  even an idle page is serviced at ~25 Hz (`user/browser/app.rs:214-252`).
  Input itself is polled in 2 ms sleeps (`syscall.rs:2208-2230`).
* **A dirty frame repaints and blits the entire screen.**  There is no
  damage rectangle, no double buffer and no vsync; a 1280x800 frame copies
  ~4 MiB before drawing (`user/browser/app.rs:1670-1706`,
  `user/browser/gfx.rs:709-724`).
* **Every DOM mutation re-parses all `<style>` blocks and re-runs the whole
  cascade and layout** (`app.rs:652-669`).  There is no incremental style or
  layout and no selector index.
* **The JS engine is a capped AST interpreter with no GC**: objects are
  reclaimed only on page load, with hard caps of 32k objects/environments
  and 2M steps (`user/browser/js.rs:32-38,415-417,5093-5132`).
* **Images are PNG-only, decoded bit-by-bit**, with no worker decode and
  only eight cached images (`user/browser/png.rs`, `image.rs`).
* **Each HTTP request uses `Connection: close` and
  `Accept-Encoding: identity`**, so no keep-alive, compression or parallel
  subresource loading (`user/browser/net.rs:928`).
* **Startup eagerly maps roughly 45 MiB** of backbuffer, PNG arena, fetch
  buffer and a 16 MiB `brk` heap, plus the 2 MiB stack
  (`user/programs/browser.rs:67-73`, `ferrum-heap`).
* **The native desktop commits the whole surface as damage**, redraws the
  panel/dock/windows on every 1 s clock tick, and text draws one clipped
  fill per lit glyph pixel (`user/desktop/toolkit.rs:1381-1390`,
  `shell.rs:1795-1815`, `ui.rs:416-436`).
* **The Wayland compositor repaints the entire scanout on every commit**,
  including a per-pixel background fill and a per-pixel ARGB blit, then
  sends full-screen `DIRTYFB` (`user/wayland/compositor.rs:4081-4236`;
  `docs/WAYLAND.md:226-237`).
* **Input passes through three polling layers**: PIT sampling at 1 kHz,
  compositor poll at 20 ms, client pump at 100 ms
  (`pit.rs:36-38`, `wayland/main.rs:194-240`, `shell.rs:1869-1887`).
* **The framebuffer is mapped with inconsistent memory types**: the kernel
  console maps it `PCD` (uncached) only when it is above the identity
  window, while the user `fb_map` maps the same physical range as plain
  write-back with no PAT/WC (`console.rs:190-221`, `user.rs:288-304`).
  On real hardware that is both a coherency risk and the slowest possible
  full-frame store path.
* **DRM is an M1 synchronous path**: one CRTC, dumb buffers, polled control
  queue, full-frame `DIRTYFB`/`TRANSFER_TO_HOST_2D`, no page flip/vblank,
  no GEM/dma-buf scanout, no GBM/EGL/GLES (`drm.rs:1221-1281,
  2974-2990`; `docs/DRM_KMS.md`).

The console renderer is the counter-example: glyph row masks and deferred
dirty-row scrolling measured 86x/250x/201x (`docs/PERFORMANCE.md:157-220`).
That strategy was never carried into the browser, toolkit or compositor.

### 2.7 The ABI split itself is now a performance problem

The native ABI is not uniformly faster than Linux, and Linux is not uniformly
better.  The split creates two incomplete implementations:

* Native v2 `syscall` is at parity with Linux (`docs/ABI_PERFORMANCE.md`),
  and native vDSO calls are 50-500x cheaper than a trap.  But native has no
  demand paging, no threads/futex, no epoll/eventfd/timerfd, no io_uring and
  no completion ring; its file I/O is chunked at 512 B/2 KiB and its
  `mmap` is eager and limited to 64 MiB.
* Linux has demand paging, COW fork, threads/futex, epoll and 286 live
  syscalls, but its fast paths are still throttled by the same global scans,
  static tables and 2 ms polling.  It has no Linux vDSO.
* The two personalities duplicate process, signal, fd, mmap and file logic,
  so every fix must be made twice or silently benefits only one ABI.

The target is not "make native a separate faster kernel".  It is **one core
implementation with two front ends**: the same `AddressSpace`, `FileTable`,
page cache and wait queues serve both.  Native keeps the low-overhead vDSO
and completion-ring ABI; Linux keeps POSIX compatibility.  Both get demand
paging, SMP, the dynamic page cache and async I/O automatically.

## 3. Target architecture

### 3.1 Principles

1. **One core, two personalities.**  Process/thread, address space, file
   table, credentials, signals, page cache, VFS, block, net and wait objects
   are ABI-neutral.  Native and Linux are dispatch/translation layers, not
   parallel implementations.
2. **SMP-first.**  Every hot structure is per-CPU or per-object.  Global
   locks exist only for cold registration, migration and accounting.
3. **Sleepable locks for I/O; spinlocks only for short, non-blocking
   critical sections.**  Interrupts are disabled for a few instructions, not
   for a disk command.
4. **Completion-based I/O.**  Block, network, file and IPC operations submit
   a request and complete through an event/queue.  Synchronous syscalls wait
   on the same completion object.
5. **Dynamic capacity with accounting.**  No app-visible fixed table; limits
   come from memory, per-user/per-cgroup quotas and explicit rlimits.
6. **4 KiB base pages plus huge pages.**  THP/PMD mappings for anon and
   file-backed hot regions; huge zero page; `MAP_HUGETLB` for JIT/heap.
7. **Keep the identity map and no default KPTI.**  `phys_to_virt(pa) == pa`
   is a performance asset: user copies, page-table walks and DMA setup need
   no temporary mappings.  Security is provided by SMEP/SMAP, W^X and
   per-process page tables; PTI is optional and PCID-tagged for hardware
   that needs it.
8. **Measure on hardware.**  TCG correctness is not performance evidence.

### 3.1.1 What to keep

The target is an evolution, not a clean-slate rewrite.  These pieces are
already right and should be preserved:

* the 16 MiB physical kernel, 64 MiB image+stack bound, 64 GiB identity map
  and `phys_to_virt(pa) == pa`;
* 4-level paging, 4 KiB leaves and the software PTE ownership bits
  (`SHARED`/`COW`/`REF`/`CACHE`), extended rather than replaced;
* demand paging and COW fork for Linux, with their proven PMM/leak tests;
* FFS2's COW metadata, checksums, superblock ring and crash matrix;
* lazy FPU switching, per-CPU GS/`PerCpu`, AP bring-up and the TLB-shootdown
  skeleton;
* the native vDSO concept, refcounted `FdTable`/`OpenFile`, and the
  `pipe` wait-queue pattern;
* the BIOS/UEFI loaders, image layout, serial test harness and the "bounded
  M1 with honest gaps" discipline.

Replace the concurrency model, the static capacity model, the page cache,
the VFS namespace, the native VM and the presentation path; do not rewrite
the boot chain, filesystem format or paging primitives for their own sake.

### 3.2 Core object model

Replace the monolithic `Task` with:

* `Thread` — kernel stack, FPU, TLS/FS base, per-thread signal mask/pending/
  altstack, rseq/clear_tid, scheduler entity, per-thread statistics.
* `Process` — PID/TGID, credentials, file table, shared signal handlers and
  process-directed pending signals, namespaces, children/wait state,
  rlimits, process-wide timers.
* `AddressSpace` — PML4, PCID, VMA tree, rmap/refcounts, `mm_users`/
  `mm_count`, page-table lock.
* `FileTable`/`OpenFile` — already partially present (`fdtable.rs`); make
  lookup RCU/refcount based and the offset atomic.
* `WaitQueue`, `Completion`, `Epoll`, `Timer`, `FutexBucket` — shared by
  both ABIs.  Every object that can block exposes `poll` readiness and a
  wake callback; epoll subscribes to the callback rather than polling.
* `ProcCache` — per-process cached `/proc` status/maps/exe data, invalidated
  on mm/credential changes, so a read does not walk every page table or VMA.

This is the change that lets native code get threads, futex, demand paging
and completion rings without a second implementation, and lets Linux code
share the fast paths.

### 3.3 CPU scheduling and entry

* **Per-CPU run queues** with a fair EEVDF-style class (`vruntime`, nice
  weighting), priority bands for RT/interactive, and a per-CPU lock.
* **Push/pull load balancing** on wake, on tick (rate-limited) and on idle;
  cache the last CPU, avoid migrating cache-hot threads.
* **Preemptible kernel:** `preempt_count` around short critical sections;
  reschedule on IRQ exit and at explicit points; long loops call
  `cond_resched`.
* **Per-CPU entry state:** move `LINUX_KERNEL_STACK_TOP`, `CURRENT_ABI`,
  `LINUX_ENTRY_RSP`, pending-mm lists and dead-thread flags into `PerCpu`
  (`linux.rs:274-291`, `sched.rs:1702-1706`).
* **No mandatory BSP pinning.**  Unpin native first, then Linux, after the
  VFS/console/driver lock audit.  Add `mm_cpumask` and targeted TLB
  shootdown for migrated address spaces.
* **Hrtimers + tickless idle:** TSC clocksource, per-CPU timer wheel,
  one-shot LAPIC/TSC-deadline programming, no 1 kHz tick when idle.
* **IRQ affinity and MSI-X steering:** deliver each queue's interrupt to the
  CPU that owns it; move USB/serial/input polling out of the PIT handler.

### 3.4 Memory management

* **`struct page` + rmap.**  Per-PFN refcount/mapcount/flags and a reverse
  mapping (per-VMA interval or physical-to-VMA chain).  This replaces the
  sparse `pageref` hash and unifies COW, page cache, memfd, DRM and shared
  anon ownership.  It is the prerequisite for reclaim, truncate-zap and
  swap.
* **Buddy allocator + per-CPU order-0 caches.**  Bitmap stays for boot and
  reservations; runtime allocation uses free lists and PCP magazines.
  No per-free reserved-range loop.
* **One demand-paged `AddressSpace` for both ABIs.**  Native gets a large
  arena, VMA permissions, fault handling, file-backed `mmap`, lazy stack
  growth and COW.  Linux keeps its layout quirks in the personality layer.
* **VMA tree** (rbtree/maple-style) with merge-on-insert, cached last hit,
  per-mm lock; range operations walk each page table once and batch
  `invlpg`/single-context `INVPCID`.
* **Page cache v2:** per-inode xarray/radix of `struct page`, per-bucket
  locks, active/inactive LRU with a clock pointer, capacity 25-50% of RAM,
  32-128 KiB readahead, fault-around (16 pages), writeback threads, dirty
  throttling and `msync`/`fsync` integration.  The readahead/fault-around
  algorithm and its storage prerequisites are researched in
  `docs/PREFETCHING.md`.
* **Reclaim/swap:** LRU scanning using PTE Accessed/Dirty, swap PTE encoding,
  zram/zswap first (no device required), optional disk swap, OOM killer
  instead of allocation failure.
* **Huge pages:** PMD COW, THP for anon, huge zero page for read-only anon,
  explicit 2 MiB/1 GiB mappings for JIT/heap; `madvise` hints.
* **Lazy exec:** map `PT_LOAD` from the page cache and fault, lazy 2 MiB
  stack and `brk`; stop reading the whole ELF into a heap `Vec`.
* **Teardown off the IRQ-off path:** deferred address-space free on a worker
  with interrupts enabled, RCU grace period before page-table page reuse.

### 3.5 VFS and filesystems

* Replace the 1,024-node array with a real VFS:
  `superblock`/`inode`/`dentry`/`file`, dynamic caches, hash-indexed dentry
  lookup, RCU path walk, per-inode/per-directory locks, LRU inode reclaim.
* Replace the linear `cache_find` with a `(mount_id, file_id)` hash and the
  sibling walk with a per-directory name hash.
* Page cache becomes the single cache for reads, writes and mmap; `read`
  copies from cache (or maps), `write` dirties cache pages and returns
  without a synchronous FFS2 commit.
* **FFS2 writeback:** batch COW metadata, delayed allocation, a writeback
  thread, `fsync`/`fdatasync` barriers, and a commit policy that is not "one
  transaction per write syscall".  Keep checksums, crash consistency and
  snapshots.  Concretely, the current commit rebuilds the checksum, free and
  refcount trees from their full item maps and writes three barriers per
  mutation (`ffs2_rw/commit.rs:232-338`); make derived trees incremental,
  add a metadata block cache, keep per-inode extent caches instead of one,
  remove the serial log line from the commit path, and make drivers stop
  flushing per write so only the commit's data→metadata→superblock barriers
  are durability points.
* Directory indexing for large directories; FFS2 extents already provide
  the right shape.  Replace the `getdents64` implementation that rebuilds
  the whole directory into a `Vec<Vec<u8>>` on every call with a cursor
  (`linux.rs:15091-15179`).
* Dynamic `memfd`/shmem objects and `MAP_SHARED` file pages; remove the
  256-object/16 MiB caps.
* `sendfile`/`splice`/`copy_file_range` from page cache without a bounce
  buffer; `O_DIRECT` for databases.

### 3.6 Block and storage

* **`blk-mq`-style multiqueue block layer:** per-CPU software queues,
  per-device hardware queues, tag allocation, merging/scheduling, async
  completions, timeouts and error recovery.
* **Drivers:** NVMe with 4-16 I/O queues, queue depth, PRP/SGL, MSI-X per
  queue and optional polling; AHCI with NCQ and MSI; virtio-blk with
  multiqueue, indirect descriptors and event index; ATA UDMA instead of PIO.
* **DMA/IOMMU:** map scatter/gather lists, no per-sector bounce buffers;
  IOMMU (VT-d/AMD-Vi) for isolation and safe user DMA.
* **MSI-X everywhere**, per-queue affinity, interrupt coalescing for
  throughput and low latency for interactive I/O.
* **Current urgent defects:** `block.rs` reads NVMe extents one sector at a
  time and allocates a `Vec` per sector (`block.rs:330-376`, `nvme.rs:1398`);
  FFS2 uses 4 KiB blocks, so an 8-sector block is 8 commands and 8
  allocations.  AHCI is limited to one page per command.  Each ATA, AHCI and
  NVMe write path also issues its own flush (`ata.rs:426-445`,
  `ahci.rs:551`, `nvme.rs:1004`), so a filesystem commit's three barriers are
  partly decorative and every small write pays a cache flush.  Fix these
  before any benchmark claims.
* **Real-hardware default:** on the target laptop the internal NVMe/AHCI
  device must be a first-class mount path, not a shell diagnostic.  The boot
  scan does register NVMe/AHCI/virtio block devices (`block.rs:753-773`), but
  the performance path and tests still assume the IDE/ATA image; make
  virtio-blk/NVMe the default for QEMU and hardware.

### 3.7 Networking and IPC

* **NAPI-style RX:** MSI-X → per-CPU backlog → bounded poll draining 32-64
  frames; TX completion reclaimed in the same pass; no 10/250 ms DD spin
  under a global lock.
* **Multi-queue** virtio-net/e1000e (and a real-hardware NIC driver);
  RSS/queue steering; 256+ descriptors; checksum offload, TSO/GSO/GRO.
* **Copy-once data path:** RX buffer → user page (or page-cache page)
  directly; TX header built in the DMA buffer, payload copied once or
  pinned from user pages.  Replace byte-at-a-time rings with `memcpy`.
* **Real TCP:** send queue with per-segment state, cwnd/ssthresh, RTT/RTO,
  SACK, window scaling, delayed ACK, TIME_WAIT, larger advertised window
  than 8 KiB.
* **Wait queues everywhere:** sockets, AF_UNIX, PTY, eventfd, timerfd,
  signalfd, inotify, io_uring poll; the `pipe::prepare_wait` lock/wake
  pattern is the model (`pipe.rs:326-360`).
* **epoll ready list:** each source calls `wake_epoll(ep, item)`; `epoll_wait`
  pops ready entries, O(ready) not O(entries); dynamic sets, EPOLLEXCLUSIVE.
* **futex:** hash buckets keyed by `(mm, address)`, per-bucket locks,
  FIFO wake, PI/robust list eventually.
* **io_uring:** worker pool for blocking file I/O, SQPOLL, IOPOLL for NVMe,
  registered/pinned buffers, linked chains, multishot, cancellations,
  timeouts, network send/recv, splice/tee.
* **Native completion ring:** a first-class native ABI using the same
  backend, not an io_uring emulation.

### 3.8 Timekeeping

* TSC clocksource with PIT/RTC calibration; `CLOCK_MONOTONIC` in
  nanoseconds; NTP/`clock_adjtime` later.
* Per-CPU hrtimer wheel; one-shot LAPIC/TSC-deadline; exact `nanosleep`,
  `clock_nanosleep`, `timerfd`, `epoll_wait` and `poll` timeouts.
* **Linux vDSO**: `__vdso_clock_gettime`, `__vdso_gettimeofday`,
  `__vdso_time`, `__vdso_getcpu` + a vvar page; set `AT_SYSINFO_EHDR`.
  This removes the trap from glibc's hottest time path.
* **Native vDSO v3:** time, ticks, getcpu, rseq, process handle; refresh
  from the TSC, not a page-table walk + CMOS read per switch.
* Fix `sleep_ms` priority decay and make `nice` real.

### 3.9 Graphics and desktop

* Set up PAT and map the framebuffer **write-combining**, not write-back
  identity and not uncached.  Use non-temporal stores for clears and
  full-width row copies; never read back a WC framebuffer.
* Damage-rect presentation for the native browser and compositor; a
  full-frame 1080p blit is ~8 MiB per frame, a damaged UI frame is usually
  <1 MiB.
* Browser/desktop event loop: replace the 40 ms `SYS_INPUT` block and the
  20/100 ms compositor/client polls with event-driven wait queues and a
  frame deadline; repaint only damaged regions; keep a style/layout cache
  and re-run only the affected subtree; add image decode workers, HTTP
  keep-alive/compression/parallel fetches, and a GC to the JS engine.
* Text: cached glyph atlas and row-mask span blits (the console path) before
  scalable TTF shaping.
* DRM atomic modeset, page flip/vblank, GEM with `struct page`/SG tables,
  dmabuf/PRIME, fences/syncobj.
* Compositor: shared-memory buffer pools, buffer age, direct scanout for
  fullscreen, multi-threaded render/input, frame callbacks.
* GPU: virtio-gpu 3D/virgl first; real AMD/Intel GPU drivers, GBM/EGL/GLES
  and Mesa are a separate multi-month workstream.  Without them Firefox
  WebRender is software-only and the desktop is CPU-rasterized.
* Native browser: tile/damage cache, async image decode, async network,
  font cache, and a JS engine strategy (interpreter now; a JIT is a separate
  project).  Real Firefox via the Linux ABI remains the benchmark target.

### 3.10 Native ABI v3 and Linux ABI

* Native: demand paging/COW, threads + futex, completion ring, fd-based I/O
  (retire path-based `SYS_WRITE_FILE`), vDSO v3, process handles, shared
  libraries/PIE or a shared runtime mapping, `mmap` flags and guard pages.
* Linux: Linux vDSO, `clone3`, full io_uring, epoll ready list, dynamic
  memfd/epoll/futex tables, `perf_event_open`, `userfaultfd` and sandbox
  gaps later.
* Both: zero-copy `sendfile`/`splice`, `mmap` of page cache, shared memory,
  `MSG_ZEROCOPY` where honest.

`docs/PROCESS_FILE_API.md` already contains a detailed v2 design for fd
handles, process handles, completion rings and page-cache I/O.  Implement
that design on the unified core instead of inventing a second native API;
the completion-ring backend is the same one io_uring uses.

### 3.11 Observability and security

* In-kernel tracepoints, per-lock contention/wait counters, scheduler
  latency histogram, page-fault and block-I/O latency histograms, PMU
  counters (`perf_event_open` for Linux apps, a native counter API).
* Lockdep/preempt-count assertions before enabling preemption.
* SMEP/SMAP/W^X stay.  PTI is optional, PCID-tagged, and enabled only when
  the CPU is vulnerable or the deployment requires it; no KPTI on known-good
  hardware keeps syscall/interrupt cost low.
* ASLR for native and Linux user mappings; KASLR optional.
* Seccomp BPF JIT/caching; capability checks on hot paths cached per task.

### 3.12 Alternatives considered and rejected

| Alternative | Why not |
|---|---|
| Microkernel or user-space drivers | The target workloads (browser, desktop, filesystem) are syscall-heavy; IPC and address-space switches would cost more than the isolation buys.  Keep a monolithic kernel with per-object locks. |
| A separate "performance kernel" for the native ABI | Duplicates VM, VFS, page cache and drivers; fixes land twice; native apps would still lack demand paging and threads.  Use one core and two front ends. |
| KPTI by default | Costs a CR3 switch on every syscall/interrupt and forces a user/kernel PML4 split.  Keep it optional/PCID-tagged for vulnerable hardware. |
| 16 KiB or 64 KiB base pages | x86-64 long mode fixes 4 KiB leaves; larger base pages would break ELF/mmap/file formats and waste memory.  Use THP/PMD mappings instead. |
| Huge pages for everything | Physical contiguity, fragmentation and fault latency; use transparent 2 MiB mappings plus an explicit 1 GiB path for large JIT/heap arenas. |
| Just enlarge the static arrays | A 64k-node array makes `cache_find`/`alloc_node` scans 64x worse and consumes `.bss`; replace the data structure and the lock. |
| Keep polling but raise the tick rate | Burns CPU, raises power/thermal load and still has a quantization floor; event-driven wait queues plus hrtimers are strictly better. |
| Per-request kernel threads for async I/O | Thread creation and scheduler churn dominate small I/O; use a bounded worker pool plus a completion ring, with SQPOLL/IOPOLL as options. |
| Disk swap before compressed swap | A 14 GiB laptop has no swap device configured; zram/zswap gives reclaim with no block-device dependency and lower latency.  Add disk swap for capacity after rmap works. |
| A second page cache for native | The cache is ABI-neutral; native should map the same pages, not duplicate them. |
| Big-bang rewrite | The boot chain, FFS2 format, paging primitives and tests are valuable.  Replace subsystems behind tested gates and keep the invariants in §7. |

---

## 4. Roadmap

Each phase is a merge gate, not a promise.  Work in isolated worktrees per
`AGENTS.md`; merge only tested files.  Performance gates are same-boot A/B
ratios plus a hardware run.

### Phase 0 — measure and remove self-inflicted overhead (2-4 weeks)

| Task | Why | Evidence | Risk |
|---|---|---|---|
| Skip `itimer_poll`/`posix_timer_poll` when no timer is armed; generation counter or per-process armed mask | Removes 384+16 slot scan from every syscall/switch | `linux.rs:15876-15880,19791`; called at `syscall.rs:381`,`sched.rs:839` | Low |
| Cache the native vDSO physical page in `Task`; refresh time from TSC/PIT, read RTC at most once per second | Removes page-table walk + CMOS read per switch | `linux.rs:333-342`, `user.rs:59-104` | Low |
| Stop unmapping kernel-stack slots on reap, or reuse without a TLB shootdown | Removes a 6.4 ms TCG broadcast + 200 ms bound from every task exit | `sched.rs:1905-1923`, `smp.rs:251-309`, `docs/SMP.md:332` | Low/medium |
| Fix `sleep_ms` priority decay; make `nice`/priority stable | Removes priority inversion/starvation | `sched.rs:996-998,124-128` | Low |
| `memcpy` pipe/AF_UNIX rings instead of byte loops; 4 KiB chunks | 64 KiB transfer drops from ~131 k locked iterations | `pipe.rs:245-280`, `linux.rs:1648-1656` | Low |
| Batch `poll` fd copies; batch `mincore` bytes | Removes per-fd/per-byte user copies | `linux.rs:7287-7302,3708-3727` | Low |
| Page-cache eviction clock pointer instead of a 16 Ki scan; skip `sync_range` unless dirty | Insert/teardown no longer O(16 Ki) | `vfs.rs:3011-3029,3418-3447` | Low |
| SIMD `memcmp`/`memmove` in userlib and JS runtime | Browser parsing/TLS compare is currently byte-at-a-time | `user/userlib.rs:696-712,671-694`, `user/js/rt.rs:246-285` | Low |
| Default `make run` to `-smp 4`, virtio-blk, KVM when available | Developer-visible performance and fewer stale assumptions | `Makefile:305-318` | Low |
| NVMe multi-sector extents; AHCI >4 KiB; no per-sector `Vec` | 8x fewer commands per FFS2 block | `block.rs:330-376`, `nvme.rs:1398` | Low/medium |
| Remove driver flush-per-write/commit and the `kprintln!` from every FFS2 commit; keep only the data→meta→superblock barriers | Every small write currently pays a device cache flush and a serial line; recorded commits are 2-174 ms | `ata.rs:426-445`, `ahci.rs:551`, `nvme.rs:1004`, `ffs2_rw/commit.rs:388` | Low/medium |
| Raise native file read/write chunks to 64 KiB/1 MiB (or map the page cache); `getdents64` cursor | 64 KiB native write is currently 32 x 2 KiB commits; 10k-file directory is O(n²) | `syscall.rs:781-829`, `linux.rs:15091-15179` | Low |
| Skip per-4 KiB page validation for non-`MAP_FIXED` lazy `mmap`; validate the range once | 64 GiB `PROT_NONE` reservation is 16.7M iterations with IF=0 | `linux.rs:3293-3310` | Medium |
| Reuse kernel stacks from a per-CPU cache instead of 15 zeroed pages per thread | Thread creation cost and memory; 128 slots x 64 KiB | `vmm.rs:695`, `sched.rs:1459` | Low |
| Event-driven epoll ready list (start with pipes/sockets) | 16 entries, full rescan, 2 ms sleep | `linux.rs:10740-10741,11463-11506` | Medium |
| Browser damage-rect blit + double buffer; replace the 40 ms input block with wait/frame deadline | Full-frame 4 MiB copy at ~25 Hz idle | `user/browser/app.rs:214-252,1670-1706` | Low/medium |
| Raise M1 caps behind a feature flag (page cache 128-256 MiB, VFS nodes 8-16 Ki, tasks 512, epoll 1 Ki) to unblock app tests | Buys time before the dynamic rewrite; exposes next bottleneck | see Appendix A | Medium |

Expected: a visible drop in per-syscall and per-switch cost, 4-10x IPC
throughput, much lower reap latency, and 10-100x on small-write/fsync-heavy
workloads.  These are A/B measured, not architectural claims.

Phase 0 is deliberately parallelizable into isolated worktrees with disjoint
file scopes:

| Stream | Owned files | Payload |
|---|---|---|
| Entry/timer | `linux.rs` (entry/timers), `sched.rs`, `user.rs` | timer-scan gating, vDSO PA cache, priority decay, kstack reuse |
| IPC | `pipe.rs`, `unix_socket.rs`, `pty.rs`, `linux.rs` (IPC), `syscall.rs` (native I/O) | memcpy rings, 4 KiB/64 KiB chunks, wait queues, poll batching, native chunk caps |
| Storage | `ffs2_rw/*`, `mount.rs`, `block.rs`, `ata.rs`, `ahci.rs`, `nvme.rs` | flush removal, multi-sector NVMe/AHCI, commit batching, getdents cursor |
| Userland/UI | `user/userlib.rs`, `user/js/rt.rs`, `user/browser/*`, `user/desktop/*`, `user/wayland/*` | SIMD string ops, damage-rect blit, 40 ms input fix, glyph spans |

Do not merge a stream that changes a shared file (`linux.rs`) without a
serial rebase and the matching subsystem gates.

### Phase 1 — SMP core (2-4 months)

1. Per-CPU entry state (`PerCpu` fields; GS-relative assembly), per-CPU
   pending-mm/dead-thread lists.
2. Lock audit: per-mount/per-inode locks, per-object IPC locks, console
   lock, driver locks; no IRQ-off I/O.  Add a sleepable mutex/rwsem.
3. Per-CPU run queues + EEVDF + push/pull balancing; keep the global queue
   only as a fallback during bring-up.
4. Unpin native user tasks; validate on 4 CPUs; then Linux tasks.
5. Preemptible kernel with `preempt_count`; move teardown out of
   `SCHED_LOCK`.
6. Hrtimers/tickless and IRQ affinity.
7. Dynamic task/thread allocation and PID allocator.

Gate: 4-way parallel user workload scales >3x; `make test-smp` with user
tasks on APs; `make test-linux`, `test-threads`, `test-fs`, `test` pass;
no lockdep/race reports.

### Phase 2 — unified VM, page cache and reclaim (2-4 months)

1. `struct page` + rmap + page refcounts; move crate/COW ownership onto it.
2. Buddy + per-CPU page allocator; remove reserved-range scan from free.
3. Page cache v2: per-inode, dynamic capacity, clock LRU, readahead,
   fault-around, writeback thread, dirty throttling.
4. VFS/inode/dentry RCU caches; dynamic nodes; remove 1,024/linear lookup.
5. Unified demand-paged native address space and lazy ELF/stack/brk.
6. VMA tree, range unmap/TLB batching, lazy exec.
7. THP, huge zero page, `madvise`; zram/swap/OOM after rmap is proven.

Gate: 64 MiB file map faults with <1 disk read per page after warm-up;
Firefox/libxul startup no longer re-reads hundreds of MiB; native 32 MiB
`mmap` is lazy and within 2x of Linux; fork/COW/teardown leak-free; VFS
100k-node workload; `make test-linux`, `test-fs`, `test-ffs2`.

### Phase 3 — async I/O, block and network (2-3 months)

1. blk-mq, MSI-X, NVMe multiqueue, AHCI NCQ, virtio multiqueue, ATA DMA.
2. Async completion plumbing used by synchronous syscalls and io_uring.
3. Wait queues for every object; epoll ready list; futex hashing.
4. TCP send queue/cwnd/SACK/window scaling; NAPI RX, TX completion, larger
   rings, checksum/TSO offload, zero-copy user buffers.
5. io_uring worker pool, SQPOLL/IOPOLL, pinned buffers, links, multishot.
6. Native completion ring over the same backend.

Gate: 4 KiB random read/write IOPS target, sequential GiB/s, TCP throughput
on a 1 GbE/10 GbE link, 1-byte pipe/AF_UNIX latency <50 us, epoll 10k fds,
no IRQ-off stalls.

### Phase 4 — presentation and real applications (3-4 months)

1. PAT/WC framebuffer, damage-rect blit, compositor shared buffers.
2. DRM atomic/GEM/dmabuf, virtio-gpu 3D, then a real GPU driver.
3. Multi-threaded compositor; direct scanout; frame callbacks.
4. Native browser tile/damage/async; Linux vDSO; Firefox GTK/Wayland.
5. Native shared libraries/PIE and threads.

Gate: 1080p desktop at 60 fps with <16 ms input-to-photon; Firefox window
with real page; native browser frame time; 8+ CPU utilization in a parallel
build.

### Phase 5 — scale and maturity

NUMA/SRAT/SLIT, x2APIC, CPU hotplug, IOMMU, power management, per-cgroup
memory/CPU/IO, huge pages for file cache, KPTI option, perf tooling,
physical-hardware CI.

If only one month is available, do Phase 0 plus the FFS2/block fixes: they
are local, measurable, and remove the worst app-visible stalls.  If one
quarter is available, add the SMP core (Phase 1).  The unified VM/page-cache
rewrite (Phase 2) is the next quarter and the prerequisite for calling the
result a general-purpose OS rather than an M1.

---

## 5. Performance targets

All targets are **[T]**.  Current values are **[M]** only where a recorded
measurement exists; otherwise they are **[I]** from code structure.

| Metric | Current | Target | Notes |
|---|---|---|---|
| User CPUs used | 1 (BSP) [I] | all online (16 on target) | SMP phase |
| Native v2 `getpid` | 0.6-1.6k TCG cyc across sessions [M] | ≤50% of current TCG; <100 ns on hardware | Phase 0 removes scans |
| Native vDSO `getpid` | ~28.5 TCG cyc [M] | unchanged | already good |
| Legacy `int 0x80` `getpid` | ~5,577 TCG cyc [M] | legacy only | keep v2 |
| Context switch | ~4,472 TCG cyc lazy [M] | ≤2,000 TCG; <1 us hardware | Phase 0/1 |
| Clock syscall | ~975 TCG cyc [M] | Linux vDSO ~30-50 cycles | Phase 1/2 |
| 1-byte pipe ping-pong | 174 us waitq [M] | <20 us | memcpy + wake |
| Pipe 4 MiB stream | 8.6 MiB/s [M] | >100 MiB/s | memcpy/ring |
| epoll wake latency | 2 ms floor [I] | <50 us | ready list |
| epoll entries | 16 [I] | memory-limited | dynamic ready list |
| Anonymous 32 MiB `mmap` | ~250-450 M TCG cyc eager [M] | metadata-only; fault per page | unified VM |
| 64 GiB `PROT_NONE` mmap | 16.7M page loop, IF=0 [I] | O(VMAs), no page loop | Phase 0/2 |
| 64 KiB native file write | 32 x 2 KiB FFS2 commits [I] | one write, one dirty range, one fsync commit | Phase 0-2 |
| FFS2 single commit | 2-174 ms TCG [M] | <1-5 ms target; fsync-only durability | Phase 0/1 |
| File fault readahead | 1 page per fault, 3-page read [I] | 16-128 KiB fault-around | Phase 2 |
| Page cache | 32 MiB fixed [M] | 25-50% RAM, reclaimable | Phase 2 |
| COW fork shared pages | ~65 Ki refs [I] | physical memory limited | struct page |
| Disk 4K random | ATA PIO ms-scale [I] | 50k IOPS target | blk-mq |
| Disk sequential | ~100 KiB/s IDE PIO [M] | >1 GiB/s NVMe, >400 MiB/s SATA | drivers |
| TCP window | 8 KiB [I] | 64 KiB+ with scaling | TCP |
| Sockets | 64 [I] | memory-limited | dynamic |
| VFS nodes | 1,024 [I] | memory-limited, hashed | VFS v2 |
| Tasks/threads | 128 [I] | memory/PID limited | dynamic |
| Framebuffer | WB identity / cached user [I] | PAT WC + damage | Phase 4 |
| Browser input/frame | 40 ms input block, full-frame blit [I] | event-driven, damage, 60 fps target | Phase 4 |
| Boot to shell | 18-26 s TCG [M] | not a goal on TCG; <2 s hardware target | separate |

Do not quote these targets as achieved.  Every one needs the same-workload
before/after measurement described in §6.

---

## 6. Measurement plan

The current `tests/perf` suite is a good start but cannot prove the target
architecture:

1. **Hardware/KVM runner.**  Pin vCPUs, disable frequency scaling, run on
   the target Ryzen 9 8945HS, record `perf stat` (cycles, instructions,
   cache/TLB misses, branch misses), and keep TCG only for correctness.
   Without this, PCID/THP/NUMA/IRQ claims are unprovable.
2. **In-kernel telemetry.**  TSC deltas around syscall entry/dispatch/exit,
   pick/publish/CR3/FPU/IPI, page fault, wait/wake, lock acquisition and
   block/network completion; per-lock wait-time counters; scheduler latency
   histogram; page-fault and IO latency histograms; `/proc`/native exposure.
3. **Benchmark matrix:** syscall entry (native v2/Linux/int80/vDSO); context
   switch and wake latency; fork/exec/spawn/wait; mmap/fault/COW/THP;
   page-cache warm/cold/readahead/writeback; VFS open/stat/readdir at
   1k/10k/100k nodes; pipe/AF_UNIX/eventfd/epoll/futex at 1/64/1k/10k;
   block 4K random and 1M sequential at queue depth 1/32/128; TCP/UDP
   loopback and host-forwarded, 1/64 connections, 64 KiB/1 MiB transfers;
   native browser page load/frame time; desktop input-to-photon; 4/8/16-way
   parallel compile; boot.
4. **A/B discipline.**  Same boot/image, interleaved kernels, medians and
   p99, not a single minimum.  Keep `tests/perf/compare.py`; add a
   hypothesis line and a rollback gate for every change.
5. **Regression gates.**  Performance changes must also pass the functional
   suites for the subsystem (`test-linux`, `test-threads`, `test-fs`,
   `test-ffs2`, `test-net`, `test-smp`, `test-browser`, `test-desktop`,
   `test` and `verify`).

---

## 7. Risks, non-goals and invariants

Risks:

* **Lock-order bugs and data races.**  The tree uses `static mut` heavily;
  unpinning user tasks exposes every "BSP-only" assumption.  Add lockdep and
  preempt-count assertions before enabling preemption.
* **IRQ-off I/O removal is invasive.**  `MOUNT_LOCK`, `NET_LOCK`, `PIPE_LOCK`
  and `SchedLock` all need redesign together with their callers.  Do it
  before unpinning.
* **`struct page`/rmap changes the ownership contract** used by COW, page
  cache, memfd, DRM, FFS2 and teardown.  Never add swap on top of the sparse
  hash; move ownership first.
* **ABI break for native.**  Raising the 64 MiB window and changing
  `user.ld`/`validate.sh` affects every in-tree binary.  Keep a compatibility
  layout during migration.
* **Measurement risk.**  TCG host load moves absolute cycles by 2-3x.  No
  cross-session comparisons; no "faster than Linux" claim without matched
  hardware runs.
* **GPU scope.**  A real AMD/Intel GPU driver + Mesa + EGL is a multi-month
  project.  Software rendering with WC/damage is the honest interim target.
* **Security/performance trade.**  No default KPTI helps syscall cost but
  leaves Meltdown-class exposure on vulnerable CPUs; PTI must be optional,
  PCID-tagged and measured when enabled.

Non-goals:

* Do not switch to a microkernel or user-space drivers for performance; the
  IPC cost would exceed the gains for this workload.
* Do not micro-optimize before SMP and the I/O locking model; a faster
  `getpid` on a single frozen core is not progress.
* Do not raise static caps without replacing the linear scans; a bigger
  array makes the scan slower.
* Do not claim swap/reclaim/THP/PCID/GPU performance without the matching
  hardware evidence.
* Do not keep the `int 0x80` path as the native default; v2 `syscall` is
  already 3.4x faster [M].

Invariants to preserve:

* Kernel at physical 16 MiB, 64 MiB image+stack bound, 4..16 MiB Linux
  low window, 64 GiB identity/PMM ceiling.
* `phys_to_virt(pa) == pa`; kernel pages never user-accessible; W^X.
* FFS2 crash consistency, COW snapshots and checksums.
* Boot order `vmm -> pmm -> heap -> gdt/idt/linux -> drivers/VFS -> sched`.
* BIOS and UEFI boot and the existing serial gates.

Real-hardware reality check (not performance claims):

* Physical boot has **not** been verified.  The loaders use firmware
  services, but the first hardware boot is still an experiment
  (`docs/HARDWARE.md`).
* NVMe/AHCI devices are registered by the block layer, but the test and
  performance paths still assume the IDE/ATA image; confirm the target
  laptop's NVMe is actually mounted before measuring storage.
* There is no AMD/Intel GPU driver, no Wi-Fi driver and no I2C-HID
  touchpad support.  A real laptop will have a GOP framebuffer and possibly
  no network.  GPU/EGL/Wayland performance targets are therefore QEMU-only
  until those drivers exist.
* QEMU TCG inflates traps and I/O; no absolute latency claim transfers to
  silicon without the hardware runner in §6.

---

## Appendix A — capacity inventory (current)

| Object | Limit | Location |
|---|---:|---|
| Tasks/threads | 128 | `sched.rs:14` |
| Kernel stack | 64 KiB/task, 128 slots | `vmm.rs:99-100` |
| VFS nodes | 1,024 | `vfs.rs:21` |
| Mounts | mount table bound | `mount.rs` |
| Sockets | 64, backlog 4 | `net.rs:143-147` |
| Pipes | 128, 8+8 waiters | `pipe.rs:11-17` |
| PTYs | 8 | `pty.rs:33` |
| epoll | 32 × 16 entries | `linux.rs:10740-10741` |
| eventfd / timerfd / signalfd | 8 / 8 / 32 | `linux.rs:10664,10689,16194` |
| futex waiters | 64 global | `linux.rs:18027` |
| memfd | 256 objects, 16 MiB each, 4,096 file pages | `memfd.rs:24-29` |
| io_uring | 16 rings, 64 files, 16 buffers, 64 polls | `io_uring.rs:37-45` |
| inotify | 8 instances, 64 watches | `inotify.rs:42-45` |
| SysV shm/sem/msg | 64 each, 128 attachments | `sysv_ipc.rs:94-97` |
| DRM | 16 GEM, 8 dumb, 128 MiB total | `drm.rs:74-78,146-148` |
| Page cache | 32 MiB, 8,192 pages, 16 Ki slots | `vfs.rs:2820-2841` |
| Page-ref hash | 128 Ki entries (~65 Ki shared pages) | `pageref.rs:16-23` |
| PMM | 64 GiB ceiling; 256 MiB max contiguous | `pmm.rs:20,40` |
| APs | 4 started, 16 slots | `docs/SMP.md` |
| Network frame | 2 KiB buffers, 32 descriptors | `e1000.rs:13-15` |
| TCP window | 8 KiB, MSS 1200, one unacked segment | `net.rs:150-176,2921` |

## Appendix B — highest-value source references

* Scheduler/SMP: `kernel/src/sched.rs`, `kernel/src/smp.rs`,
  `kernel/src/apic.rs`, `docs/SMP.md`.
* Entry/syscalls: `kernel/src/isr.s`, `kernel/src/linux.rs:274-415`,
  `kernel/src/syscall.rs`, `docs/SYSCALL_ABI.md`.
* VM: `kernel/src/vmm.rs`, `kernel/src/pmm.rs`, `kernel/src/pageref.rs`,
  `kernel/src/linux.rs`, `docs/DEMAND_PAGING.md`.
* Cache/VFS: `kernel/src/vfs.rs`, `kernel/src/mount.rs`,
  `kernel/src/ffs2.rs`, `docs/PAGE_CACHE.md`, `docs/FFS2_KERNEL.md`.
* Block: `kernel/src/block.rs`, `ata.rs`, `ahci.rs`, `nvme.rs`,
  `virtio_blk.rs`.
* Net/IPC: `kernel/src/net.rs`, `e1000.rs`, `virtio_net.rs`,
  `unix_socket.rs`, `pipe.rs`, `io_uring.rs`, `fdtable.rs`.
* Presentation: `kernel/src/console.rs`, `drm.rs`, `user/browser/gfx.rs`,
  `user/desktop/*`, `docs/DESKTOP.md`, `docs/DRM_KMS.md`.
* Measurements: `docs/PERFORMANCE.md`, `docs/ABI_PERFORMANCE.md`,
  `docs/NATIVE_API_PERF.md`, `docs/PIPE_WAITQ.md`, `tests/perf/`.
