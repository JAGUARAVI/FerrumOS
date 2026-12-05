# Roadmap and verified gaps

This is the current gap list, not a historical plan. It is derived from the
code and the gates that exist in this tree. Items leave this page when the
implementation and its test land; git history records when that happened.

## Verified baseline

At the tree used for this consolidation:

- BIOS and UEFI boot from the same 512 MiB hybrid image; the serial suite runs
  38 cases per firmware (`make test`), including the devtmpfs console/evdev
  permission assertions.
- Kernel base `0x01000000`, 64 MiB image+stack bound, `__kernel_end`
  `0x2203000` and `__stack_top` `0x2283000` (10,728,776-byte raw kernel
  image, 19.4 MB / 18.5 MiB linked start..stack span; re-measure after each
  merge).
- Four-CPU SMP bring-up with per-CPU state and a global run queue; ring-3
  tasks are BSP-pinned (`make test-smp`).
- Native ABI numbers 0..109 (66 retired, 93/95-96 reserved), with vDSO v3,
  batched I/O, registered poll sets, COW fork, native threads/join/detach,
  native futex, `mprotect` guard pages, the auth block 98-101 (`cred`,
  `session`, `audit`, `peercred`), network control 102 (`netctl`
  GET/DHCP/SET) / 103 (`hostname` GET/SET), 104 reserved for networking,
  versioned VFS `stat_meta` 105, native `chdir`/`getcwd` 106/107, 108
  reserved and the kernel-mediated ICMP echo 109 (`/bin/ping`); 110-127
  remain reserved.  Native `Principal`/`ProcessCred`/
  `ThreadCred`/`Authority`, sessions and a bounded audit ring are live; Linux
  and native exec apply setuid/setgid with real `AT_SECURE`; the `/disk/etc`
  Argon2id shadow seed backs `login`/`su`/`passwd` (`make test-auth`).  A
  native libpam-compatible `libpam.so.0` with sixteen module DSOs and a
  graphical display manager (typed greeter, PAM session worker, logind
  registration, installed `.desktop` session chooser, `ferrum-session`,
  logout-to-greeter) are live (`make test-pam`, `make test-dm`,
  `make test-dm-sddm`, `make test-dm-hyprland`).  This is not Linux-PAM binary/module compatibility,
  LSM, userns or multi-tenant security parity.
- Linux ABI matrix: 386 table entries, 368 live, 18 `ENOSYS`, 386 with a
  direct probe reference, 100 required-headless calls
  (`tests/linux/syscall-matrix.tsv`).
- FFS2 is the `/disk` filesystem: 384 MiB partition in a 512 MiB image,
  read-only and read-write kernel mounts, COW commits, power-cut matrix,
  persistent snapshots, xattrs/ACLs and a 300 MiB file test.
- ATA (bus-master DMA with PIO fallback), AHCI, NVMe and virtio-blk storage; FAT32 on the ESP and scratch
  volumes; MBR/GPT including backup-header recovery; 512-byte and 4Kn sectors.
- e1000/e1000e/virtio-net/RTL8139, IPv4 client/server with bounded
  UDP/ICMP fragmentation/reassembly, boot DHCP, native 102/103, the Settings
  CLI/store, DNS/NTP and IPv6 loopback/link-local/NDP/SLAAC paths (see
  [NETWORKING.md](NETWORKING.md) for the exact external-IPv6 claim).
  e1000e has one shared MSI-X notification vector and IPv4 TCP/UDP checksum
  offload with polled/software fallback; no per-queue/TSO/RSS/hardware
  VLAN offload/IPv6 offload.  AR9271 USB WiFi is a hardware-blocked M0 scaffold, not an
  interface.
- xHCI HID/hubs/3.x/BOT storage, HDA playback with a bounded mixer, virtio-gpu
  KMS and a Vulkan probe.
- Native desktop and minimal Wayland compositor, opt-in master/stack tiling
  M1, in-tree native browser with TLS/HTTP2, a real non-headless Firefox
  toplevel with a local three-colour page, GTK3/GTK4 windows, and the native
  four-pane Settings GUI in the optional desktop image.
- Native `cp`/`mv`/`rm`/`mkdir`/`rmdir`/`touch`/`find`/`which`/`less` and
  the nano-compatible `edit` TUI, driven through real PTYs on BIOS+UEFI by
  `make test-userland`.
- Security: DAC/credentials, ACL-aware VFS checks, capabilities, seccomp
  strict/filter, ChaCha20 CSPRNG, W^X user images, SMEP/SMAP and Linux ASLR
  M1 (bounded stack/mmap/PIE/ld.so randomization). No KPTI, native ASLR/KASLR,
  IOMMU or verified boot.

These are test-machine results under QEMU TCG. They are not physical-hardware
validation.

## Current blocker lanes (2026-11-28)

Each lane runs in an isolated worktree and is merged only with a guest gate.
The status is the measured state, not a completion claim.

| Blocker | Lane | Current work / evidence |
|---|---|---|
| X11 | `x11-full` | **PASS** (`make test-x11` on `49925655`, and `make test-dm-x11` on `717b3d89`): Xwayland through the Linux ABI on the native compositor, XKB helper, WM and xeyes, plus the typed-greeter/PAM/logind rootless Xwayland session with QMP pixels/key/logout; the AF_UNIX listener `accept_waiters`/`EPOLLET` refill fix is covered by `make test-waitq` (BIOS+UEFI) and `make test-linux-ipc-et` |
| ALSA/PulseAudio | `audio-full` | **PASS**: Intel HDA playback + post-mixer sink-monitor capture (`make test-audio`); real `libasound.so.2` playback/capture (`make test-audio-alsa`); native PulseAudio v20 server + real/in-tree libpulse monitor (`make test-pulse`, BIOS+UEFI); unprivileged DM session as uid 1000 (`make test-audio-session`: PAM/logind, root-owned 0666 nodes, second-open EBUSY, real libpulse+libasound, WAV). Capture is the sink monitor, not an ADC/microphone; no udev/ACL/seat policy or physical-hardware claim. |
| GPU/EGL | `gpu-full` | render node + GBM/KMS + Mesa softpipe EGL/GLES2 is **PASS** (`make test-egl`); `make test-drm` verifies the master/auth/plane path; **virtio-gpu virgl 3D UAPI is merged** (`make test-virgl`: `VIRGL-PROBE-PASS`, Mesa `virgl` renderer, five exact host readbacks, advancing submit counter; `test-egl` green on the same kernel, host virglrenderer + llvmpipe); `make test-egl-gbm` proves the ADDFB2/scanout binding, `make test-de-hyprland` selects guest virgl with `wl_shm` FBO readback when a host render node exists, and `gnome_test.py --mode nested --gpu require` proves nested GNOME X11 virgl plus non-black QMP pixels (`wallpaper=25896`) |
| D-Bus services | `dbus-full` | **PASS** (`make test-dbus-full`): broker, libdbus client, activation, Properties, notifications, logind. **PASS** (`make test-dbus-services`): system+session buses, `.busconfig` user/group policy, GDBus auto-start/fd pass, network/settings services |
| libpam + login manager | `pam-dm` | **PASS** (`make test-pam`/`make test-pam-session`/`make test-pam-maturity`/`make test-dm`): native libpam ABI + twenty-one modules + a GNOME-shaped C-client session + typed greeter/installed session chooser/PAM/logind/Sway+GTK and rootless Xwayland X11 sessions/logout |
| /proc, /sys, 47 ENOSYS | `abi47` | **merged `dfc189f3`**: 386-entry Linux table, 368 live dispatch arms, 18 ENOSYS (the removed/config-out set only), real `openat2` (`RESOLVE_*`), `mseal`, `membarrier`, `fsopen`/`fsconfig`/`fsmount`/`move_mount`, `open_tree_attr`, `file_getattr`/`file_setattr`, `listns`, `fchroot` and `rseq_slice_yield`; `SYSCALL-NEXT-GATE-PASS` BIOS+UEFI; `/proc/<pid>/auxv`, personality, oom_score_adj, comm and the DRM/input/net/cache `/sys` topology are live; `make test-procsys` PASS BIOS+UEFI |
| GCC/LLVM, Python, Node | `toolchain-full` | **merged `fd794ffe`**: in-guest GCC 13.3.0 with PIE `cc1`/`cc1plus`; exact guest C and C++17-thread compile/run PASS (`3bfe9372`/`cd129b91`); Clang/LLVM 18.1.3, GNU binutils, CPython 3.12.3, Node 18.19.1 and Rust `std` remain in `make test-toolchain`; a single full-suite run after the GCC merge is pending a reachable KVM host (`ahci1:0` whole-disk write + `TOOLCHAIN: PASS` was measured before that merge) |
| Hyprland/GNOME and DEs | `de-full` | **PASS** for the full `.fpkg` install/reboot/Sway+GTK session/QMP pointer+keyboard+pixels on QEMU/KVM (release evidence); the merged-main native desktop gate is **PASS** (`make test-desktop` on `8943a25f`); the TCG full-package path passes install/reboot/session/input but its fixed-coordinate pixel calibration needs a follow-up; the SDDM/X11 login-manager lanes are **PASS** (`make test-dm-sddm`/`make test-dm-x11`); the installable nested Hyprland `.fpkg` gate is **PASS** (`make test-dm-hyprland` on `9e714dbc`/`61767eb4`; `misc:vfr=false` is required for the nested software-output damage path); GNOME package installability is **PASS** (`make test-gnome-pkg`), `make test-gnome-gpu` proves headless Mutter/Cogl virgl, and `gnome_test.py --mode nested --gpu require` proves nested X11 virgl plus non-black QMP pixels (`top-bar-dark=8783`, `wallpaper=25896`); the DE `.fpkg` gate (`test-de-hyprland`) passes with `renderer=virgl`. The DM login GPU path (`test-dm-hyprland` on `34363307`) now selects virgl for the unprivileged user after devtmpfs was fixed to apply each device row's mode (`SESSION-GPU mode=virtio-gpu renderer=virgl`, Hyprland `Renderer: virgl`, QMP green/blue then red/yellow, logout to a repainted greeter, logind poweroff); presentation remains GPU render + CPU composite, with no physical-GPU or dmabuf-scanout claim |
| per-thread SIGSYS mask | `sigmask-fix` | **PASS**: blocked-signal mask, `sigmask_test.py`, seccomp SIGSYS |
| exFAT | `exfat-m1` | read/write M1 is **PASS**; `make test-exfat` is in the release gate |
| NTFS | `ntfs-m1` | **PASS** on merged main (`RESULT: PASS`, all four volumes, dirty-volume warning, unchanged fixture hashes); `make test-ntfs` |
| package repository M1 | `pkg-m1` | **PASS** (`make test-pkg-repo`): index, SHA-256, resolver, installed.db, lock |

Infrastructure landed on main: `tools/test_farm.py` (load/core + free-memory +
KVM + learned-runtime host scoring), `make kernel-remote` (39.8 s incremental
kernel build on the KVM host), and `FERRUM_QEMU_ACCEL=kvm` for every slot-wrapper
caller.  Verified on the 16-core KVM host: BIOS and UEFI 36/36; the in-guest
TinyCC gate (5.4 s/5.5 s), the full musl/libc++/pthreads gate (3.4 s/4.8 s) and
the Rust `std` gate (3.5 s/4.9 s); and the focused `statx`/`wait4`/seccomp
probes.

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
  virtio-blk + FFS2 and BIOS + ATA paths.  A real non-headless Wayland
  `xdg_toplevel` and a local three-colour page inside that window are proven
  under QEMU TCG; the default stage remains `about:blank`.  The about:blank
  window runs the Linux content sandbox at level 3 (seccomp-bpf + broker;
  live `Seccomp: 2`/`NoNewPrivs: 1`).  The three-stage network-window gate
  passes with the FFS2 free/refcount/checksum fix (`6be4deee`, evidence
  `tests/firefox/evidence-2026-11-28-net-reset/fix3/`): HTTP 200, a 302
  redirect to the trusted HTTPS listener, a trusted HTTPS 200 and a
  rejected-certificate page with no plaintext request on the bad listener;
  exact titles, QMP pixels, sandboxed e10s content (`Seccomp: 2`/
  `NoNewPrivs: 1`) and shell return are recorded.  Guest NSS-open,
  input/IME, e10s content paint (the local-page stage is an explicit
  single-process fallback) and the GPU process remain blockers.  ATA
  bus-master DMA removed the old PIO stall.  `gfxtest` returned EOPNOTSUPP
  in earlier traces; the latest trace produced none, but the failure is not
  proven fixed.
- Missing stack: a working guest NSS SQL open, `gfxtest`/gdk-pixbuf, larger
  libxul arenas, full `MAP_SHARED`/page-cache behavior, GTK/WebKit paths,
  X11 or a complete Wayland toolkit surface, GPU/EGL, and audio.  The native
  PulseAudio server and real libpulse client path now exist
  (`make test-pulse`), but Firefox audio output has not been exercised end to
  end and remains unproven.
- Next browser milestone: e10s content paint under the level-3 content
  sandbox, replacing the single-process page fallback.  The 2026-11-25 audit
  found the default top-level `file://` content process already has a global
  read policy and no broker denial; the remaining leads are document/stream
  delivery or painted-frame IPC/shm (H3) and a zero-size/solid-colour viewport
  (H4).  The prepared patch makes the page gate multi-process and requires the
  `Seccomp: 2`/`NoNewPrivs: 1` proof.  The 2026-11-26 A/B ruled out the
  `file://` remote type: serving the identical fixture over `http://` (real
  guest e1000 GET, `Web Content` leader, `Seccomp: 2`/`NoNewPrivs: 1`) paints
  0/0/0 px, and `browser.tabs.remote.separateFileUriProcess=false` on the
  original `file://` URL (document moves to the normal `web` process) also
  paints 0/0/0 px.  Contents and sandbox are fine in both; the content process
  logs `PresShell::Paint, first paint` and one `Completed transaction id 1`,
  but the parent `WebRenderBridgeParent` never calls `CompositeToTarget`/
  `MaybeGenerateFrame` for the non-root content pipeline `1500000000` (only for
  the chrome pipeline).  Remaining lead is therefore the universal e10s
  content-frame publication/composite path, not `file://` routing, the broker
  or the network layer.  Do not claim the page stage is sandboxed until a QEMU
  run paints and proves it.
- Zen has not run. Do not describe any of this as Firefox parity.

## P2 — Linux ABI completion

The 18 no-dispatch `ENOSYS` rows are the removed/config-out set: x86_64 Linux
itself answers `sys_ni_syscall` for them.  They exclude the facility-level
handlers that are live dispatch arms but return `ENOSYS` because the kernel
lacks the underlying object (perf events, BPF, protection keys,
Landlock, `memfd_secret`, LSM attributes), plus subcommand-level gaps.  The
matrix is a dispatch contract, not semantic completeness.  The next
correctness batch is `readv`/`writev` IOV_MAX (currently 16 in M1), real
`getrusage`/`wait4` rusage and `statx` `AT_EMPTY_PATH`/`STATX_MNT_ID`, then
mount fundamentals (`tmpfs`, `MS_BIND`, `MS_REMOUNT`) before the new mount API.

The facility-level short list, in active isolated lanes:

- protection keys, Landlock domains, `memfd_secret`, LSM attributes;
- permission-class fanotify (`FAN_CLASS_CONTENT`/`*_PERM`) and FID reporting,
  which need the permission-event response path and exportfs handles;
- `ptrace` and `process_vm_*`, richer `waitid`/`rusage`, scheduler policy
  control;
- complete device and filesystem `ioctl` coverage for third-party toolkits.

Do not add a syscall number just to remove an `ENOSYS` row; the matrix is a
contract, not a score.  A facility that cannot be honoured returns the Linux
config-out error until its real implementation lands.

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

- FFS2 correctness batch 1: `fsync`/`syncfs` must flush dirty `MAP_SHARED`
  page-cache pages; make rename replacement atomic for FFS2; add
  orphan/unlink-while-open.  Then raise `NAME_MAX` to 256 and grow/evict the
  VFS node table, implement real `fallocate`/`PUNCH_HOLE`, `statfs` inode
  counts and `SEEK_HOLE`/`FIEMAP`.  No ext4/XFS/Btrfs parity.
- FFS2: quotas, project IDs, LSM labels, online fsck/repair and orphan cleanup,
  writable snapshots/rollback, reflink/clone, resumable delete, parent chains,
  verified snapshot fsck and encryption.
- Access-ACL enforcement across every VFS operation and every filesystem, with
  a POSIX ACL test matrix; default ACL inheritance on all create paths.
- FAT12/FAT16/FAT32 are read/write (fixed root, 12/16-bit FAT encode, LFN,
  arbitrary-offset reads and writes, FSInfo and clean-shutdown maintenance).
  Bare `mount` auto-detects all three widths and mounts read-write; add `ro`
  for read-only.  Still absent: non-ASCII LFN creation/UTF-16, a growing
  FAT12/16 fixed root, a journal (a crash between the two FAT copies needs
  `fsck.vfat`), multi-LUN USB and hardware validation.
- exFAT read/write M1 is implemented (`kernel/src/exfat.rs`): boot-region and
  backup checksums, allocation bitmap, up-case table, UTF-16 names,
  `NoFatChain` and FAT chains, VDL zero fill, create/write/append/truncate/
  unlink/mkdir/rmdir/rename and the volume dirty flag.  TexFAT, 4Kn fixtures,
  crash consistency beyond the dirty flag, POSIX metadata and physical media
  remain absent; see `docs/FILESYSTEM.md` §10b and `make test-exfat`.
- ext2/ext3/ext4 are read/write only for unjournaled volumes with `metadata_csum`
  (CRC32C) or no checksum.  Journal replay/commit, crc16 `uninit_bg`, htree
  maintenance beyond linearizing a depth-0 tree, xattrs/ACLs, quotas, fsck/repair
  and physical-media validation are still absent; crash consistency is ordered
  writes, not transactions.
- VFS: node indices are `u32` and the cache grows to 262,144, but 64-byte
  names and fixed per-path limits remain; the page cache is bounded at
  32 MiB.
- Block: hotplug/rescan beyond USB, multipath/RAID, device removal while
  mounted and physical-hardware/UDMA-mode ATA coverage; the LBA48 high-offset
  and injected-failure gates passed on QEMU.

## P4 — desktop and Wayland

- Desktop M-D0: move frame callbacks and `wl_buffer.release` after the
  once-per-poll composition; the current commit-time emission risks buffer
  reuse and contradicts the frame-pacing docs. Then M-D1: `xdg-activation-v1`,
  `idle-inhibit-v1` and `wp_primary_selection_v1`; then layer-shell (fix
  windows covering the panel) and frame pacing/flip completion. Defer
  multi-output, GBM/EGL/GLES, IME, accessibility, portals and X11.
- X11/XWayland, GBM/EGL/GLES, dmabuf and explicit sync.
- Full xdg-shell coverage: subsurfaces/popups are present only in the bounded
  compositor; layer-shell, xdg-decoration, fractional scale and multi-output
  are absent.
- Toolkit parity: GTK3/GTK4 windows render, but Qt/Electron/WebKitGTK app
  coverage, IME, accessibility, clipboard UI and drag-and-drop are incomplete.
- A GPU compositor, display hotplug, DRM master/auth and physical GPU drivers.
- logind/session management and a usable multi-user desktop.

- Hyprland audit: the installable nested session (`ferrum-hyprland` `.fpkg`,
  Aquamarine 0.2 on the native `wl_shm` compositor, DM/PAM/logind) is live
  (`make test-dm-hyprland`).  A full DRM/GBM Hyprland desktop remains
  blocked on GBM/EGL/GLES, DRM atomic/planes/vblank, libinput/udev/seatd
  and Xwayland.  The bounded Hyprland-class tiling M1 is landed
  (master/stack, four workspaces, gaps/borders, keybinds, QMP pixels); it is
  not Hyprland parity.  The native Settings GUI M1
  (System/Network/Appearance/About) is landed.  See ledger T34/T47.

## P5 — networking

- NET-A1: compute the software IPv4 UDP TX checksum; expose all interfaces
  (eth0/eth1/VLANs) read-only through netlink, `/proc/net` (now implemented:
  `dev`, `if_inet6`, `tcp`, `tcp6`, `route`, `arp`) and `SIOCGIF*`
  getters with stable ifindex; relax the carrier gate on `socket()`/`bind()`.
  Then nonblocking connect/send + `SO_ERROR`, DHCP T1/resolver propagation,
  route metrics/`SO_BINDTODEVICE`, IPv6 MLD/RDNSS/AAAA, SYN cookies/RST
  validation, broadcast/multicast and AF_PACKET capture. No Linux networking
  parity.

- IPv6: extend and harden the bounded external SLAAC/NDP path; MLD,
  DHCPv6/RDNSS, AAAA DNS, IPv4-mapped dual-stack sockets and Internet-scale
  routing are open.
- IPv4: bounded UDP/ICMP fragmentation and reassembly are implemented (8192
  bytes, four slots, strict overlap policy). PMTUD/DF, SACK, SYN cookies, full
  congestion control and a complete TCP state machine remain open.
- Netlink: read-only route dumps; no configuration, wireless or link-state
  events.
- AR9271/ath9k_htc is a hardware-blocked M0 (USB/firmware/HTC/WMI, no scan,
  association, WPA2 key install or netdev registration).  Bounded two-NIC and
  software 802.1Q M1 are implemented (`make test-net-vlan`); bridging/bonding,
  QinQ, hardware VLAN offload and general router/firewall support are open.
  IPv6 SLAAC remains primary-interface only.  A single e1000e MSI-X
  notification vector and IPv4 checksum offload are present.  No
  physical-NIC/IOMMU/offload-parity claim.
- Socket scale: fixed 64 server sockets, backlog 4, polled `netd` plus the
  optional one-vector MSI-X notification; no `SO_REUSEPORT` groups.

## P6 — kernel and hardware

- Driver M1: multi-vector MSI/MSI-X allocation + per-entry dispatch, proven by
  two NVMe I/O queues with distinct completion vectors (keep the polled
  fallback).  Then virtio MSI-X, xHCI event MSI-X, AHCI MSI/NCQ and e1000e
  per-queue vectors; DRM vblank timestamps/page-flip/ADDFB2 is the next
  compositor-facing driver step.  No per-CPU queues, IOMMU/interrupt
  remapping, hotplug or physical-hardware claim.
- Physical-hardware validation beyond the BIOS/UEFI boot paths.
- IOMMU, x2APIC, MSI steering, interrupt coalescing, and broader ATA DMA
  coverage on physical hardware.
- Linux-task SMP and scheduler load balancing; ring-3 tasks are BSP-pinned.
- Suspend/resume, CPU hotplug, NUMA.
- More than 64 GiB is untested; high memory above 12 GiB is unproven.
- Kernel hardening: KPTI, native ASLR/KASLR, stack canaries, a strict W^X kernel mapping
  and an audit of the remaining infallible allocations.

## P7 — userland and system

- PID 1, full PAM module discovery/`dlopen`, LSM and writable home
  directories.  Local shadow login/su/passwd, the native libpam stack and a
  graphical display manager exist (`/disk/etc`, `make test-auth`,
  `make test-pam`, `make test-dm`, `make test-dm-sddm`); the console still
  starts as root by default and `/etc` is not a bind mount.  `pam_limits` does not yet have a
  kernel rlimit backend.
- Service supervision exists (`svcd`/`svc`) but is not systemd/PID 1.
- Package management is a local `.fpkg` v1 format with a deterministic host
  builder, v2 metadata sidecars and a canonical unsigned `index.json`; guest
  index/sidecar consumption, remote repositories, signatures, version
  constraints and dependency solving are absent.
- Native C/C++/Rust SDK (post-alpha): host cross-toolchain and bounded guest
  wrappers that emit native-ABI ELFs linked with the FerrumOS sysroot.  The
  full runtime (`make sdk-musl`) now provides musl (ISO C11/POSIX) and
  libc++/libc++abi/libunwind with exceptions, RTTI, pthreads and
  `std::thread`; **TinyCC runs inside the guest** (`/disk/bin/tcc`, native
  ET_EXEC) and `make test-sdk-cc` compiles and runs C programs from the guest
  shell.  Still open: Rust `std`, an in-guest C++/Rust compiler, and dynamic
  linking/`dlopen`.  The generated program must use native syscalls, not the
  Linux ABI.  M1 is static `ET_EXEC` with no
  `PT_INTERP`/`NEEDED` and must add `.init_array`/`.fini_array` + crt0 (C/C++
  static constructors), the minimal libc/C++ runtime and the Rust shim.  GNU
  hash, SONAME/RPATH, DSO TLS, `PT_GNU_RELRO`, symbol versioning and IFUNC
  are M2 dynamic-DSO work, not M1.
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
