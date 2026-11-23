> **Status note (2026-11-23):** this file is a historical plan.  The authoritative
> implemented/verified state is `docs/AGENT_LEDGER.md`.  Several items below that
> say "remaining" have since merged: native D-Bus M1, GTK3/GTK4 demo windows,
> the bounded page cache, IOAPIC/MSI, ACLs/xattrs, and Unix sockets/
> `SCM_RIGHTS`/memfd/PTY.  Firefox/Zen, X11/EGL, quotas/fsck repair and Linux-
> task SMP remain open.

# FerrumOS roadmap and remaining work

This is the living plan. It is based on the user's direction (a mature
general-purpose OS intended to replace Linux, real hardware, Firefox/Zen,
desktop environments, mature filesystems, native performance) and the reports
from every completed subagent. The per-agent evidence is in
[AGENT_LEDGER.md](AGENT_LEDGER.md).

**Status labels:** `merged` = in the main git tree and tested; `isolated` =
complete in a subagent tree, not yet integrated; `running` = subagent active;
`design` = document only; `blocked` = waiting on a named prerequisite.

## Current verified baseline

- BIOS and UEFI boot; 36/36 serial cases on each firmware.
- Native userland; graphical desktop (terminal/files/browser/monitor/about);
  in-tree browser with ES5-subset JS and a bounded PNG `<img>` decoder
  (`make test-browser-img`).
- 16 MiB kernel base, 64 MiB image+stack bound; 4 CPUs online (A18); lazy
  FPU/PCID merged (PCID untested under TCG).
- 512 MiB sparse images; 384 MiB FerrumFS2 `/disk` (u64 files, tested 300 MiB),
  FerrumFS1 fixture, 1024 VFS nodes;
  MBR+GPT (backup recovery), FAT32 LFN create/rename.
- Linux ABI: static/dynamic/PIE glibc, ld.so, high mmap, pthreads/futex/TLS,
  QuickJS ES2020, Boa ES2024.
- Native Boa: 3.05 MiB `/disk/bin/js`, ES2024 subset + DOM/events, no ABI.
- Compressed initrd; A26 16 MiB relocation, A18 SMP, A33c lazy FPU/PCID and
  A38 USB storage are merged; `make verify` checks BIOS+UEFI (21 checks each).
- Native vDSO: pid/ppid/uptime calls 17–58× cheaper than Linux syscalls in
  measured TCG runs; raw native `syscall` at parity.
- Native POSIX shell M1 (`53ea838c`) now has in-place `SYS_EXEC`/`exec`, and
  external non-native ELFs fall back to `SYS_SPAWN_LINUX`; `make test-shell`
  runs dynamic dash as a Linux child with matching status.  Bash 5.2
  loadable builtins and zsh 5.9 modules are proven through the Linux ABI.
- Linux memory API completion: real `munmap`/`mremap`/`mincore`/`mlock`/
  `madvise`, plus pidfd handles with poll readiness and `waitid(P_PIDFD)`;
  `make test-linux` covers both.  QEMU 82574L/e1000e is a separate NIC gate
  (`make test-net-e1000e`).
- VFS mount table + FAT32 (A14), dynamic fd table (A30), fork/exec/signals
  (A21), FFS2 read-only (A32) and read-write/COW/crash (A37), USB storage +
  USB 2.0 hubs/hotplug (A38) and SMP (A18) are merged.
- Linux ABI now includes fork/exec/wait/signals, epoll/eventfd/timerfd,
  select/pselect6, getdents64/*at/statx, AF_INET TCP/UDP client sockets with
  poll/select readiness, glibc `getaddrinfo` (`/etc/hosts` + DNS), wall
  clock/nanosleep, real cwd/relative paths, POSIX locks, inotify, statfs/fsync,
  DAC credentials/permissions (K-18 M1), a seeded ChaCha CSPRNG and 4Kn
  logical sectors; FFS2 RW has 16/16 write/crash checks and persistent
  snapshots M2 have 53/53 checks (generation pinning, read-only snapshot
  mounts, create/delete crash matrix). Firefox 160.0.1 `--version` runs;
  headless rendering is still blocked.

## P0 — stabilize and integrate (do first)

1. **A14 is merged**: VFS mount table, FAT32 read/write/LFN, block layer and
   ATA/AHCI/NVMe mounts; BIOS/UEFI, FS, Linux, threads, browser, nativeJS/DOM
   pass on the 16 MiB kernel. `/disk`+`/esp`+`/mnt/fs2`+`/mnt/fat` work.
2. **Merge A22** (AF_UNIX, SCM_RIGHTS, memfd/MAP_SHARED, PTY/termios, poll).
   Preserve A21/A25 fd/process work; adapt to the dynamic fd table.
3. **A25 is merged** via A30: dynamic 1024/65536 refcounted fd table,
   AF_UNIX/SCM_RIGHTS, memfd/MAP_SHARED, PTY/termios and poll; 129 IPC + 7
   fdtable checks pass. The 16-fd cap is gone.
4. **A26 is merged** (kernel relocation above 16 MiB, 64 MiB kernel+stack
   bound; BIOS/UEFI 12/12 and Linux/threads/native-JS pass). Keep loaders,
   mkdisk header and Linux PML4 mapping in sync on future base changes.
5. **A19 Linux high-memory bug fixed:** `linux::build_low_pml4` now maps
   1..64 GiB supervisor identity pages, so Linux tasks can reach every page the
   PMM manages. `tests/linux/abi_test.py` accepts `FERRUM_TEST_MEMORY` and the
   ABI suite passes at 12 GiB, including 64 MiB high anonymous and file-backed
   mmap.
6. Re-run: `make test`, `test-linux`, `test-threads`, `test-fs`, `test-net`,
   `test-browser`, `test-usb`, `test-nativejs`, `test-dom`, `test-gui`,
   `test-fs-ahci`, mount/FAT32 scripts, `tests/ffs2/run.sh`, `tests/perf`.
   Commit only after the combined tree is green.
7. **Security P0** (`/home/ubuntu/FerrumOS-security-review-2026-11-21.md`):
   K-01 user-copy huge-page USER/canonical check; K-02 user-fault IRQ_LOCK
   leak; K-03 ABI gate; K-04 fd cleanup; K-05 thread identity; K-06
   parent/ownership; K-07 socket refcount; K-08 OOM; K-09 AC/SMAP; drivers
   K-11..K-16; network; U-01 build/userland. Do not expose the browser/JS or
   untrusted code until K-01/K-02 are proven fixed with PoCs. Security agent
   A31 owns remediation and `docs/SECURITY.md`; integration agents must
   preserve the fixes.

## P1 — Firefox / Zen (the browser target)

A21 has implemented fork-like `clone`, `execve`, `wait4`, process groups,
signals, `pipe2`/`dup2`/`sendfile`, `epoll`/`eventfd`/`timerfd` and blocking
`poll` directly on the A26 16 MiB kernel and A30 dynamic fd table. Real PIE
dash pipelines/external commands pass, and BIOS/UEFI, Linux+IPC, threads, FS,
browser and Boa gates are green. Remaining: COW fork, tty job control/termios
signal delivery, rusage/waitid, `EPOLLEXCLUSIVE` and nested epoll (edge and
one-shot modes are now implemented).
- Unix sockets + `SCM_RIGHTS`, `memfd`, `MAP_SHARED`, PTY/termios (A22).
- Real Firefox bundle test: 331 MiB, 90 libs, PIE, libxul 181.6 MiB; 2 GiB
  image/1.5 GiB FS, headless first (A23, now on latest2 with A21).
- Then GTK/Wayland/X11, fonts, D-Bus, NSS/certs, profile, sandbox.
- Anonymous mmap is demand-paged and COW `fork` is implemented (A66);
  file-backed mmap is still eager and 256 MiB/map. libxul still needs a
  larger arena, a page cache, `MAP_SHARED` and swap/reclaim.

Exit criterion: a real Mozilla binary exits 0 and produces expected output;
no VM, no reimplementation, no compatibility claim before that.

## P2 — filesystem maturity / FFS2

**Kernel mount/real-device integration is no longer blocked:** A14 now has a
mount table, block layer and ATA/AHCI/NVMe sector adapters. Wire FFS2 into it.

1. **FFS2 kernel read-only mount (A32) and read-write M1 (A37) are merged**:
   `ffs2_core` integrated, ATA/partitioned/AHCI/NVMe mounts, COW commits with
   data/metadata/superblock barriers, write/truncate/create/mkdir/unlink/rmdir,
   strict writable-mount cross-checks and a five-stage power-cut matrix.
   Persistent snapshots M2 are merged (create/list/delete, read-only mounts,
   generation pinning, 53/53 checks); rollback/writable snapshots,
   permissions, link/symlink, mmap and kernel fsck repair remain next.
2. **FFS2 host write/COW/crash** (A27) remains the reference implementation:
   allocation, metadata reserve, packed checksums, refcounts, COW B-tree
   commits, superblock ring, deterministic `CrashBlockDevice`, old-block
   release, 229 crash images old-or-new clean. The kernel M1 ports the
   minimum correct subset; reflink/rename/link/symlink stay host-only.
3. **Snapshots/reflink** (A28): O(1) roots, generation-pinned GC, read-only
   snapshot mount, resumable delete; refcount tree tests. Kernel M2 is merged;
   rollback, writable snapshots/clones, reflink ioctl and parent chains remain.
4. **Permissions/ACLs/quotas/xattrs/timestamps** (A28 host codecs): kernel
   DAC mode/uid/gid enforcement and FerrumFS1/FFS2 persistence are merged
   (K-18 M1); nanosecond timestamps/btime, relatime, POSIX ACL xattr
   encoding, project IDs, quota tree and EDQUOT remain.  Hard links/symlinks
   are active in an isolated tree.
5. **Real-device integration**: MBR and GPT partition scan (protective MBR,
   primary GPT header/entry CRC, type-GUID mapping, 32-volume cap), mounting
   FFS1/FAT32/FFS2 on ATA/AHCI/NVMe. GPT backup-header recovery and 4Kn
   logical sectors are implemented (FAT32 4K BPB, FFS2 4K blocks; FerrumFS1
   remains 512-byte-only); hotplug/rescan remain future work.
6. **Maturity gaps**: journal vs COW decision is settled (COW metadata);
   fsck host-only; no online repair; no RAID/multi-device; no encryption/dedup
   in v1. FAT32 rename (same/cross-directory, LFN-preserving) is implemented; it still
   lacks exFAT/FAT12/16 and non-ASCII LFN creation.

## P3 — desktop environments / Wayland

The native desktop is real but is not a Wayland compositor. Hyprland/GNOME/
KDE require:

- Wayland server/client, `wl_shm`, `xdg-shell`, shared memory (A22 memfd),
  Unix sockets/SCM_RIGHTS (A22), epoll/eventfd (A21).
- DRM/KMS (`/dev/dri/card0`), dumb buffers, page flip, GBM, EGL/GLES
  (software/llvmpipe initially), and `/dev/input/eventN` evdev + udev
  netlink.  **M1 is implemented**: virtio-gpu 1.0, KMS resources/connector/
  CRTC/encoder, dumb-buffer mmap, DIRTYFB/SETCRTC/flag-less PAGE_FLIP and a
  QMP-screendump test (`docs/DRM_KMS.md`, `make test-drm`).  Missing for a
  compositor: GBM/EGL, addfb/GEM/flip events, DRM master/auth, hotplug and
  physical GPU drivers.
- libinput/libevdev, libxkbcommon + xkb-data, libseat/logind/D-Bus.
- GTK3/Pango/Cairo/fontconfig/freetype for Firefox.
- XWayland/X11 compatibility for legacy apps.

Order: PTY/IPC → evdev/DRM → minimal `wl_shm` compositor → Weston/Sway
headless → DRM backend → Hyprland → GTK/Firefox.

Status (2026-11-22): G0–G3 (threads/futex, high mmap, AF_UNIX+memfd,
epoll/eventfd/timerfd) are verified.  Native AF_UNIX/SCM_RIGHTS/memfd/shared
mmap/DRM/evdev/ioctl/poll are merged (A59), and the G6 `wl_shm` compositor
now has a tested native build (`make test-wayland-native`): the same
protocol/compositor/shm core runs as a freestanding `no_std` native ELF with
AF_UNIX/`SCM_RIGHTS`, memfd `mmap_fd`, DRM dumb buffer and evdev input, and
serves both a native Rust wire client and the real Linux-ABI
`libwayland-client`.  It is still a bounded minimal core, not a desktop.
G4 evdev/devtmpfs is **merged**
(`2114fb5e`), G5 DRM/KMS M1 is **merged** (`5e13e1c6`), G6 minimal `wl_shm`
Wayland compositor is **merged** (`8fd26159`), and G7 M1 is **PASS**
(`0d6661a3`): a real `libwayland-client` `wl_shm`/xdg-shell client maps and
paints on the G6 compositor (`make test-libwayland`, QMP pixels).  Weston/Sway,
GBM/EGL, Hyprland, X11 and windowed Firefox are not working; GTK3/GTK4 demo clients pass on the shipped compositor.  There is no
GBM, EGL/GLES, libinput, D-Bus/logind, X11/XWayland or toolkit support on main
yet; the native desktop is not a Wayland compositor.

## P4 — SMP and memory

- **SMP (A18, M1 hardening):** MADT LAPIC/IOAPIC, INIT-SIPI-SIPI
  trampoline, per-CPU GDT/TSS/IDT/APIC timer/stacks, per-CPU scheduler and
  IPIs.  M1 starts at most four APs; `-smp 4` shows four online CPUs and
  marked workers on every CPU, `-smp 8` proves extra CPUs are skipped, and
  `make test-smp` requires TLB-shootdown acknowledgements plus the `-smp 1`
  regression suites.  USB storage (A38) is merged: BOT/SCSI on xHCI, `usb0`
  mounts FAT32/GPT/FerrumFS/FFS2, 512-byte sectors, root ports/hub topology,
  PIT hotplug and EBUSY/OFFLINE mounted removal; one LUN, no SuperSpeed/UAS/MSI.
- **Memory (A19):** 64 GiB design ceiling, dynamic bitmap, 1 GiB pages above
  8 GiB (2 MiB fallback), 12 GiB tested. Linux PML4 now maps 1..64 GiB. Extend
  `alloc_contig` (already 256 MiB) and add NUMA/hotplug later.
- **Memory API:** `munmap` really unmaps/releases pages and splits VMAs;
  `mremap` grows/moves/shrinks (and honours `MREMAP_FIXED`); `mincore`,
  advisory `mlock`/`mlock2`, and `madvise(MADV_DONTNEED)` are wired.
  Anonymous private mappings are demand-paged, and `fork` is copy-on-write
  (`docs/DEMAND_PAGING.md`). Still no swap/reclaim/page cache/reverse map,
  no file-backed demand below 1 MiB, and shared-mapping `mremap` is rejected.
- **4 MiB (A26):** relocate kernel above 16 MiB, 64 MiB bound, BIOS/UEFI
  loaders, Linux PML4 executable mapping. Then kernel growth is no longer
  wedged under the Linux window.

## P5 — process/file API and performance

- Dynamic fd table (A25) is the foundation; A22/A21 must use it.
- Implement A24’s v2 API: `spawn_ex`, process handles, shared `OpenFile`,
  `openat2`/`statx` rights, `io_ring_*` submission/completion rings,
  multishot/cancellation, page cache, `mmap2`, `memfd`, `splice/sendfile`.
- Keep Linux compatibility mapping for dash/glibc/Firefox.
- Native vDSO and v2 `syscall` are merged; measure and extend to more calls.
- Benchmarks: `tests/perf/run_bench.py`, `run_fast.py`; report TCG vs KVM,
  queue depth, cache state and write amplification.

## Ambitious phase (2026-11-22, parallel workstreams)

The current main has a native shell with exec/Linux fallback, native PTY/
signals, native AF_UNIX/SCM_RIGHTS/memfd/DRM/evdev/ioctl/poll, a PNG-capable
in-tree browser, POSIX timestamps, pidfd, e1000e and FFS2 RW/snapshots.  The
following are active in isolated worktrees and are merged only after their
gates pass:

1. **Modern browser:** native TLS/HTTPS (rustls/WebPKI, A73) is merged.
   HTTP/1.1 HTTPS, redirects and certificate failures pass; HTTP/2 is an
   active native transport stream.  The shipping browser is 100% native ABI
   Rust with its own DOM/CSS/JS (`make test-browser-native-abi`); a dedicated
   native-engine stream is extending DOM/CSS/JS.  Blitz is a Linux-ABI
   reference renderer only.  Blockers remain async/QUIC, full DOM/CSS/JS,
   SpiderMonkey/Gecko parity, GTK/Wayland and GPU.
2. **Memory:** Linux anonymous demand paging/COW (A66) and FFS2 large files
   are merged.  A bounded page-cache/file-backed demand stream is active;
   swap/reclaim, reverse mapping and a larger high arena remain.
3. **Filesystem:** FFS2 is the default `/disk` (A72), >256 MiB files and
   snapshots are tested.  Page cache, links/ACLs/xattrs are present; quotas, fsck repair and rollback/
   writable snapshots remain.
4. **Wayland/desktop:** the native `wl_shm`/xdg-shell compositor (A64) and a
   native desktop/toolkit M1 (A83) are merged with QMP pixels/input; D-Bus is
   active.  GBM/EGL, dmabuf, layer-shell/xdg-decoration, clipboard/DnD, IME,
   XWayland, toolkit clients and session/logind remain.
5. **GTK/WebKit/NSS/profile/sandbox:** native D-Bus M1 is merged; GTK3/GTK4 demo clients pass; WebKit/X11,
   NSS/trust store, writable profile, fontconfig and Gecko remain blockers.
   Strict seccomp/no_new_privs are merged; filter BPF/namespaces are absent.
6. **Shell:** native interactive job control is merged (A65); line editing and
   persistent history are active.  Arrays/`[[`, process substitution and
   traps remain.
7. **Networking:** IPv6 `::1` ICMPv6/UDP/TCP and Linux `AF_INET6` (A67) are
   merged; NDP/SLAAC/DHCPv6, external IPv6, AAAA/getaddrinfo and dual-stack
   listeners remain.
8. **Userland/services:** `.fpkg` (A69), `id`/`whoami`, base files and the
   native coreutils are merged; a service supervisor is active.  Writable
   homes, login/su/PAM/shadow, package repository/signatures and remote
   updates remain.
9. **Audio:** Intel HDA playback M1 (A68) is merged with WAV evidence; no
   ALSA/Pulse/mic/mixer/hotplug claim.
10. **SMP:** M1 (up to 4 APs, xAPIC, per-CPU timer/idle, TLB IPIs) is merged;
    ring-3 is BSP-pinned and x2APIC/NUMA/hotplug/load balancing remain.
11. **D-Bus / service manager / page cache / virtio / HTTP2** are active
    streams; merge only after their gates, exact PASS lines and gaps are in
    AGENT_LEDGER.md.

No item is claimed complete until its `make` gate, evidence and honest gaps
are recorded in AGENT_LEDGER.md.

## P6 — shells and userland maturity

- Native `/bin/sh` M1 is **merged** (`53ea838c`, A46): lexer/parser,
  expansion, globbing, pipelines, redirects/heredocs, functions, builtins,
  `SYS_SPAWN_EX`/`SYS_DUP2`; `make test-shell` compares builtins against a
  dash oracle.  In-place `SYS_EXEC`/`exec` (A49) and the native→Linux child
  fallback (A52) are merged; dynamic dash runs from the native shell with
  status propagation.  The native PTY/termios/session/signal ABI (58–67,
  A55) and native interactive job control (`jobs`/`fg`/`bg`/`kill %n`,
  Ctrl-Z/SIGTSTP, `wait_status`, A65) are merged; the shell still needs
  line editing/arrow-key history, persistent history, arrays/`[[`/process
  substitution and traps.
- Linux shell path: dash scripts, interactive dash PTY job control
  (`test-dash-job`), real GNU bash 5.2.21 with real `.so` loadable builtins
  (`62b8c039`, A47) and real zsh 5.9 modules (`823ff5f8`, A50) are merged.
  Next: BusyBox/mksh, then fish.
- Coreutils: native Rust programs or BusyBox/toybox via Linux ABI; no libc in
  native userland.
- User/group database: `/etc/passwd` + `/etc/group` + NSS `files` are in the
  initrd and glibc `getpw*`/`getgr*` pass (`passwd_probe`); native `id`,
  `whoami`, `date`, `uname`, `env`, `sleep`, `df`, `free`, `ps`, `ifconfig`,
  `hostname`, `uptime`, `mount`/`umount`, `wc`, `head` and `grep` are in the
  serial suite.  Login/`su`/PAM/shadow, writable homes and a PID-1 service
  manager are still absent; a userland supervisor is active.
- Service manager/init, `/proc`-like introspection, logging and package/asset
  management remain next.

## P7 — real hardware validation

QEMU is not enough. Required: UEFI Secure Boot disabled, GOP framebuffer,
NVMe/AHCI disks, xHCI HID, serial console, power/reset, then I²C HID,
WiFi/Ethernet, GPU/DRM, audio, battery/thermal, SMP, suspend/resume.
Every driver claim needs a physical-machine log, not only QEMU.

## Non-goals / honest limits (current)

- No Linux kernel/VM; no binary compatibility beyond the syscall ABI.
- SMP is merged (A18) but ring-3 tasks are pinned to the BSP; no load
  balancing, x2APIC, IOAPIC routing or MSI/MSI-X yet.
- Real Mozilla Firefox 160.0.1 `firefox-bin --version` runs on BIOS and UEFI;
  headless `about:blank` writes a real PNG.  Arbitrary page rendering, a
  window, Wayland/Hyprland/GTK and Zen do not.
- FFS2 kernel read-only, read-write/COW and persistent snapshots are merged;
  DAC credentials/permissions, ACL storage/enforcement and xattrs are merged.  Quotas,
  capabilities, hard links/symlinks, mmap/page cache and kernel fsck repair
  remain.
- FerrumFS1 now persists mode/uid/gid; FAT32 metadata is not persisted and
  neither has a journal.  POSIX conformance is not claimed without tests.
- No hardware-validated NVMe/AHCI/xHCI; all current drivers are polled and
  QEMU-tested.
- No GPU acceleration, WiFi, audio, thermal, suspend or physical-machine
  driver log.

## Working rules

- Isolated copies per agent; merge only tested files; keep the main tree green.
- Commit coherent milestones; build artifacts/targets ignored.
- No claim without command output; if blocked, name the exact syscall/test.
- Update this roadmap and AGENT_LEDGER.md whenever an agent returns.

## P8 — Performance optimization backlog

These are explicitly tracked because they matter for a real OS. Each needs
before/after measurements on the same workload; no unmeasured claim.

| # | Item | Why it matters | Acceptance | Status |
|---|---|---|---|---|
| O1 | **SMP scheduler/PMM/heap/VFS** | one BSP does everything; host parallelism unused; `static mut` correctness risk | 4 APs online, per-CPU timers/IPIs/scheduler, tasks on all 4 CPUs; `-smp 1/2/4` BIOS + UEFI PASS; 1-CPU suites green | **merged M1**; max 4 APs, ring3/shell pinned CPU0, xAPIC only; `make test-smp` no speedup claim |
| O2 | **Lazy FPU switching** | `fxsave/fxrstor` on every switch even for integer tasks | save/restore only when FPU/SSE was used; #NM or dirty tracking; context-switch benchmark + pthread/browser correctness | **merged**; 2.65× paired integer switch |
| O3 | **PCID** | every CR3 write flushes the TLB; PGE toggle on Linux switches | enable CR4.PCIDE, per-address-space PCID, INVPCID on teardown/unmap; measure switch/TLB-heavy loops; fallback if unsupported | **code merged**; TCG lacks PCID/INVPCID, no performance claim |
| O4 | **Console glyph cache/blitting** | each glyph writes 128 pixels one at a time; scrolling copies rows; `dmesg` 16 KiB is slow | 86× print, 250× 1000 lines, 201× scroll; scroll smear fixed; screenshots verified | **merged** |
| O5 | **Pipe wait queues** | **merged** (`9f1baac0`): 1-byte ping-pong median **174 us vs 2004 us (11.5x)**, 4 MiB stream **8.58 vs 1.95 MiB/s (4.4x)** | wait queues/wakeups on read/write/close, no lost wakeups; `make test-pipe` gate PASS | poll/select/epoll and PTY/AF_UNIX still tick-poll; 8-waiter bound; 60 s EAGAIN deadline |
| O6 | **Huge pages for heap** | 4 MiB buffers mapped 4 KiB at a time; TLB pressure | 2 MiB-aligned 4/64 MiB allocations, 256 MiB contig cap, 4 KiB fallback; fragmentation/ENOMEM PASS | **merged**; no TCG bandwidth claim |
| O7 | **VFS initrd indexed lookup** | initrd children are a linked list; O(n) | hash/tree index for directory lookup; keep 14-node latency same or better; only worth doing before large initrds | low priority |

Rules: benchmark before/after with `tests/perf/run_bench.py` or a focused
harness; report median/range, TCG vs KVM, workload and cache state. A performance
change that cannot be measured is not merged.

## User-directed refinement backlog (2026-11-22)

These are active priorities added by the project owner.  Each runs in an
isolated worktree and merges only after its own gate, evidence and honest gaps
are recorded in `AGENT_LEDGER.md`.

1. **Graphics/GPU support:** go beyond KMS dumb buffers toward virgl/virtio-gpu
   3D contexts or a documented software GBM/EGL/GLES path; probe the available
   QEMU/host backends first and never claim hardware acceleration without
   evidence.
2. **Default desktop: end4-dots-inspired:** a polished, opinionated native
   Wayland desktop theme/layout (dark palette, rounded floating windows, top
   bar/workspaces, dock, launcher, wallpaper, keybind help) built on
   `user/desktop/`, with QMP screenshots.  It is inspired by the end4 Hyprland
   dotfiles, not a Hyprland/Hyprland-plugin port.
3. **Modern audio:** multi-stream software mixing, per-channel volume/mute,
   format/rate negotiation and control ioctls on the HDA path, with WAV/QEMU
   evidence.  No ALSA/Pulse claim until an ABI exists.
4. **Firefox/Zen:** continue the real Gecko path; the merged native TLS/HTTP2
   and page cache remove transport/memory blockers, but GTK/Wayland, NSS
   profile/trust, D-Bus/logind, fonts, sandbox/namespaces and image size remain.
5. **Complete Linux ABI:** audit every syscall against the live dispatch and
   implement the highest-value missing calls for toolkits/browsers; publish the
   matrix and keep unsupported calls explicit.
6. **Native ABI performance:** research new native syscalls (batched/completion
   rings, vDSO expansion, zero-copy I/O, page-cache hits) and require
   before/after measurements on the same workload.
7. **USB 3:** SuperSpeed root-port/hub/device handling on xHCI where QEMU can
   expose it; document unavailable USB3 link/device cases and keep USB 2.0
   HID/BOT behavior green.
8. **Optimization research:** profile boot/syscalls/FS/network/render paths,
   land only measured, low-risk improvements, and record TCG vs KVM/real
   hardware limitations.
