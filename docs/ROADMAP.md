# Roadmap and verified gaps

This is the current gap list, not a historical plan. It is derived from the
code and the gates that exist in this tree. Items leave this page when the
implementation and its test land; git history records when that happened.

## Verified baseline

At the tree used for this consolidation:

- BIOS and UEFI boot from the same 512 MiB hybrid image; the serial suite runs
  36 cases per firmware (`make test`).
- Kernel base `0x01000000`, 64 MiB image+stack bound, `__kernel_end` about
  `0x1f5a000` and `__stack_top` `0x1fda000` (12,559,616-byte kernel binary).
- Four-CPU SMP bring-up with per-CPU state and a global run queue; ring-3
  tasks are BSP-pinned (`make test-smp`).
- Native ABI numbers 0..101 (66 retired, 93/95-96 reserved), with vDSO v3,
  batched I/O, registered poll sets, COW fork, native threads/join/detach,
  native futex, `mprotect` guard pages and the auth block 98-101 (`cred`,
  `session`, `audit`, `peercred`).  Native `Principal`/`ProcessCred`/
  `ThreadCred`/`Authority`, sessions and a bounded audit ring are live; Linux
  and native exec apply setuid/setgid with real `AT_SECURE`; the `/disk/etc`
  Argon2id shadow seed backs `login`/`su`/`passwd` (`make test-auth`).  This is
  not libpam/LSM/userns or multi-tenant security parity.
- Linux ABI matrix: 379 table entries, 332 live, 47 `ENOSYS`, 276 with a
  direct probe reference, 100 required-headless calls
  (`tests/linux/syscall-matrix.tsv`).
- FFS2 is the `/disk` filesystem: 384 MiB partition in a 512 MiB image,
  read-only and read-write kernel mounts, COW commits, power-cut matrix,
  persistent snapshots, xattrs/ACLs and a 300 MiB file test.
- ATA (bus-master DMA with PIO fallback), AHCI, NVMe and virtio-blk storage; FAT32 on the ESP and scratch
  volumes; MBR/GPT including backup-header recovery; 512-byte and 4Kn sectors.
- e1000 and virtio-net, IPv4 client/server with bounded UDP/ICMP
  fragmentation/reassembly, DHCP/DNS/NTP, IPv6 loopback and
  link-local/NDP/SLAAC paths (see [NETWORKING.md](NETWORKING.md) for the exact
  external-IPv6 claim).
- xHCI HID/hubs/3.x/BOT storage, HDA playback with a bounded mixer, virtio-gpu
  KMS and a Vulkan probe.
- Native desktop and minimal Wayland compositor, in-tree native browser with
  TLS/HTTP2, Firefox `--version`, GTK3/GTK4 windows.
- Security: DAC/credentials, ACL-aware VFS checks, capabilities, seccomp
  strict/filter, ChaCha20 CSPRNG, W^X user images, SMEP/SMAP and Linux ASLR
  M1 (bounded stack/mmap/PIE/ld.so randomization). No KPTI, native ASLR/KASLR,
  IOMMU or verified boot.

These are test-machine results under QEMU TCG. They are not physical-hardware
validation.

## P0 — keep the baseline green

1. Re-run the combined gate before large merges: `make test`, `make verify`,
   `make test-linux`, `make test-threads`, `make test-fs`, `make test-ffs2`,
   `make test-pmm`, `make test-smp`, `make test-net`, `make test-wayland`,
   `make test-desktop`, and the browser native/TLS/HTTP2 gates.
2. Keep the kernel size inside the 64 MiB linker bound and update both loaders,
   `tools/mkdisk.py` and the Linux PML4 mapping if the base ever moves.
3. Re-run `tests/linux/syscall_matrix.py --check` after any Linux table change.
4. Record the command and result whenever a document claims a gate passes.

## P1 — Firefox and Zen

- Firefox 160.0.1 `firefox-bin --version` runs on the tested BIOS +
  virtio-blk + FFS2 and BIOS + ATA paths; a real page, a window and guest
  NSS-open are still blockers. ATA bus-master DMA removed the old PIO stall;
  the latest page command timed out in FFS2 commit/refcount metadata work.
  `gfxtest` returned EOPNOTSUPP in earlier traces; the latest trace produced
  none, but the failure is not proven fixed. The wrapper launcher and
  content-process startup are separate failures.
- Missing stack: a working guest NSS SQL open, `gfxtest`/gdk-pixbuf, larger
  libxul arenas, full `MAP_SHARED`/page-cache behavior, GTK/WebKit paths,
  X11 or a complete Wayland toolkit surface, GPU/EGL, and audio.
- Zen has not run. Do not describe any of this as Firefox parity.

## P2 — Linux ABI completion

The 47 remaining `ENOSYS` entries are the short list. Highest-value families:

- BPF, perf events, userfaultfd, protection keys, Landlock, fanotify, ptrace;
- the new mount API (`open_tree`, `move_mount`, `fsopen`, `fsconfig`, `fsmount`,
  `fspick`, `mount_setattr`) and mount-construction file descriptors;
- `memfd_secret`, `mseal`, `openat2` and the remaining memory-policy calls;
- full `%fs`/`arch_prctl` coverage, `modify_ldt` and the older unimplemented
  system calls where a Linux program still needs them;
- richer `waitid`/`rusage`, `ptrace`, `process_vm_*` and scheduler policy
  control;
- complete device and filesystem `ioctl` coverage for third-party toolkits.

Do not add a syscall number just to remove an `ENOSYS` row; the matrix is a
contract, not a score.

## P2.5 — native ABI completion (planned)

Native **static-PIE and dynamic linking M1 are merged** (`9d0181ec`): static
`ET_EXEC`, kernel-relocated static-PIE `ET_DYN`, and dynamic `ET_DYN` through
`/bin/ld-ferrum` with page-aligned SysV-hash DSOs and eager/lazy relocation
tests.  Native fork and threads are merged as well (`b1672560`, integrated
here): COW address spaces, blocking wait/join, per-thread TLS/FS base, native
futex, demand-zero stacks and guard pages, proven by `make test-nativefork`
(BIOS+UEFI).  The 2026-11-24 research audit
(`/tmp/ferrum-native-research/NATIVE_ABI_PLAN.md`) reviewed the isolated
prototypes and recommended this order:

- Fork first: COW address space, fd-table copy, fresh vDSO, wait status.  The
  prototype measured 4 MiB COW fork at ~1.52x the Linux control, with the
  5 ms wait poll as a first-order cost; replace it with a blocking child-exit
  wait queue and inherit signal dispositions/blocked mask and cwd.
- Threads next: explicit `SYS_THREAD_EXIT`, group-aware signals/fatal faults,
  per-thread blocked mask, any-thread join with a wait queue, guard-page
  stacks, then native futex wait/wake/requeue.  The prototype create/join path
  measured ~0.309x the Linux control; no SMP speedup is claimed while native
  ring-3 stays BSP-pinned.
- Dynamic M1 is landed; the remaining hardening is `SYS_MMAP_AT`/`SYS_MPROTECT`
  + VFS page-cache DSO mapping/RELRO, GNU hash, DSO TLS and standard
  rustc-produced DSOs.  Current support is bounded to page-aligned SysV-hash
  RELA objects with `NONE/RELATIVE/64/GLOB_DAT/JUMP_SLOT`; eager binding is
  default, lazy is opt-in, load bases are fixed and `dlopen` is absent.
- Landed numbering: 83-90 (`fork`, `thread_create`, `thread_join`,
  `thread_detach`, `gettid`, `set_tls`, `get_tls`, `mmap_lazy`), 91
  `thread_exit`, 92 `futex`, 94 `mprotect`, 97 `thread_join_timeout`; 93 and
  95-96 remain reserved.  98-101 are the auth block (`cred`, `session`,
  `audit`, `peercred`).  Never reuse 66.
- Acceptance: matched native-vs-Linux fork/thread benchmarks, BIOS+UEFI
  native suites, `make test`, `test-smp`, `test-pmm`, `verify`; no Linux
  ld.so/glibc/`dlopen`/DSO-TLS parity, native ASLR, native SMP scaling or
  physical-hardware claim.

## P3 — filesystem maturity

- FFS2: quotas, project IDs, LSM labels, online fsck/repair and orphan cleanup,
  writable snapshots/rollback, reflink/clone, resumable delete, parent chains,
  verified snapshot fsck and encryption.
- Access-ACL enforcement across every VFS operation and every filesystem, with
  a POSIX ACL test matrix; default ACL inheritance on all create paths.
- FAT32: exFAT/FAT12/FAT16 are absent; non-ASCII LFN creation and full crash
  consistency are not proven.
- VFS: 1024 nodes, 64-byte names and fixed per-path limits remain; the page
  cache is bounded at 32 MiB.
- Block: hotplug/rescan beyond USB, multipath/RAID, device removal while
  mounted and physical-hardware/UDMA-mode ATA coverage; the LBA48 high-offset
  and injected-failure gates passed on QEMU.

## P4 — desktop and Wayland

- X11/XWayland, GBM/EGL/GLES, dmabuf and explicit sync.
- Full xdg-shell coverage: subsurfaces/popups are present only in the bounded
  compositor; layer-shell, xdg-decoration, fractional scale and multi-output
  are absent.
- Toolkit parity: GTK3/GTK4 windows render, but Qt/Electron/WebKitGTK app
  coverage, IME, accessibility, clipboard UI and drag-and-drop are incomplete.
- A GPU compositor, display hotplug, DRM master/auth and physical GPU drivers.
- logind/session management and a usable multi-user desktop.

- Hyprland audit: full Hyprland/Aquamarine is blocked on GBM/EGL/GLES,
  DRM master/auth/atomic/planes/vblank, libinput/udev/seatd/logind and
  Xwayland.  The credible next step is a Hyprland-class tiling M1 on the
  existing wl_shm/xdg-shell compositor (dwindle/master, workspaces, keybinds,
  QMP pixels); it is not Hyprland parity.  See ledger T18.

## P5 — networking

- IPv6: extend and harden the bounded external SLAAC/NDP path; MLD,
  DHCPv6/RDNSS, AAAA DNS, IPv4-mapped dual-stack sockets and Internet-scale
  routing are open.
- IPv4: bounded UDP/ICMP fragmentation and reassembly are implemented (8192
  bytes, four slots, strict overlap policy). PMTUD/DF, SACK, SYN cookies, full
  congestion control and a complete TCP state machine remain open.
- Netlink: read-only route dumps; no configuration, wireless or link-state
  events.
- WiFi, VLANs and multiple NIC failover are absent.
- Socket scale: fixed 16 server sockets, backlog 4, polled e1000; no
  `SO_REUSEPORT` groups.

## P6 — kernel and hardware

- Physical-hardware validation beyond the BIOS/UEFI boot paths.
- IOMMU, x2APIC, MSI steering, interrupt coalescing, and broader ATA DMA
  coverage on physical hardware.
- Linux-task SMP and scheduler load balancing; ring-3 tasks are BSP-pinned.
- Suspend/resume, CPU hotplug, NUMA.
- More than 64 GiB is untested; high memory above 12 GiB is unproven.
- Kernel hardening: KPTI, native ASLR/KASLR, stack canaries, a strict W^X kernel mapping
  and an audit of the remaining infallible allocations.

## P7 — userland and system

- PID 1, libpam-compatible modules, a PAM guest stack, LSM and writable home
  directories.  Local shadow login/su/passwd and a bounded native session
  exist (`/disk/etc`, `make test-auth`); the console still starts as root and
  `/etc` is not a bind mount.
- Service supervision exists (`svcd`/`svc`) but is not systemd/PID 1.
- Package management is a local `.fpkg` format; remote repositories,
  signatures and dependency solving are absent.
- cgroups/resource control, per-user process limits and OOM policy.
- Browser/JS/shell sandboxing and resource limits.
- Installer, update path, recovery environment and a stable on-disk ABI.

## P8 — security

- KPTI, native ASLR/KASLR and full Linux `mmap_rnd_bits` parity; static
  `ET_EXEC` and native load addresses remain fixed.
- Quotas, OOM policy, audit and LSM labels.
- File capabilities, user namespaces and a general capability check for DAC.
- IOMMU and verified boot; unsigned images require Secure Boot off.
- A real security review of the browser, JS engines and network stack.

## Evidence commands

```sh
make test
make verify
make test-linux
make test-threads
make test-aslr
make test-fs
make test-ffs2
make test-pmm
make test-smp
make test-net
make test-ipv4-frag
make test-wayland
make test-desktop
make test-browser-native
make test-browser-tls
make test-browser-http2
make test-security
python3 tests/linux/syscall_matrix.py --check
```

The exact target list is in `make help`; the harness options are in
`tests/README.md`.
