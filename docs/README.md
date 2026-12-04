# FerrumOS documentation

This directory is the authoritative documentation for the tree in this
repository. It describes implemented behavior, bounded behavior and known
gaps. It is not a compatibility promise and it is not a substitute for the
source or the tests.

**Authority order**

1. `kernel/src/`, `user/`, `boot/`, `tools/`, `ffs2/`, `hostfs/`, `compat/`,
   `third_party/` and the `Makefile` define what the system does.
2. `tests/` and the gates named in `make help` define what has been observed.
3. These documents summarize (1) and (2). If a document and the code disagree,
   the code is correct and the document is a bug.

**Status labels**

| Label | Meaning |
|---|---|
| **Implemented** | Code exists and a named test gate exercises the path. |
| **Bounded** | Works, but only within explicit limits (capacity, protocol subset, single queue, polling, etc.). |
| **Partial** | Some paths work; named paths are missing. |
| **Design only** | A design exists; no shipped implementation. |
| **Not implemented** | No implementation is present. |

**Evidence rule**

A claim in these documents is expected to name a source file and/or a test
target. Prose that cannot be tied to either is either marked as unverified or
removed. Prior milestone names, agent branches and historical merge logs live
in git history. The one preserved exception is
[AGENT_LEDGER.md](AGENT_LEDGER.md): it is a frozen historical record of
subagent results, not current feature documentation, and it is not rewritten
by the consolidation. [ABI_PERFORMANCE.md](ABI_PERFORMANCE.md) is likewise
kept as the detailed A17/A13 measurement history behind
[PERFORMANCE.md](PERFORMANCE.md).

The test machine is QEMU with TCG; this workspace has no `/dev/kvm`. A pass
under QEMU is evidence for the emulated devices and firmware used by that
test. It is not physical-hardware validation, not a security audit, and not a
claim of Linux, Firefox, Wayland-desktop or GPU parity.

## Document map

| Document | Scope | Primary evidence |
|---|---|---|
| [ARCHITECTURE.md](ARCHITECTURE.md) | boot flow and handoff, kernel init, virtual/physical memory overview, scheduler, syscall entry, user images, VFS/driver overview, invariants | `boot/`, `kernel/src/`, `kernel/linker.ld`, `make test`, `make test-smp` |
| [BUILDING.md](BUILDING.md) | toolchain, targets, image layout, BIOS/UEFI install, fonts, test harness and test performance | `Makefile`, `tools/`, `boot/`, `system/fonts/`, `tests/cases.txt`, `tests/fonts/` |
| [SYSCALL_ABI.md](SYSCALL_ABI.md) | native ABI: entry, numbers, structures, fd/process/IPC/terminal calls, poll sets, vDSO | `kernel/src/syscall.rs`, `user/userlib.rs` |
| [LINUX_ABI.md](LINUX_ABI.md) | Linux x86_64 ABI: process/signals/fds, namespaces, IPC, procfs/sysfs, seccomp, io_uring, credentials, job control, syscall matrix | `kernel/src/linux.rs`, `kernel/src/linux_abi/`, `tests/linux/` |
| [FILESYSTEM.md](FILESYSTEM.md) | VFS, mount table, block scan, FFS2 on-disk format and kernel paths, snapshots, FAT32, 4Kn, links, hostfs | `kernel/src/{vfs,mount,ffs2*,fat32,block}.rs`, `ffs2/`, `tests/fs/` |
| [MEMORY.md](MEMORY.md) | PMM, frame database, heap, demand paging, page cache, readahead/prefetch | `kernel/src/{pmm,frame,pageref,vmm,heap}.rs`, `tests/pmm/`, `tests/linux/` |
| [SMP.md](SMP.md) | AP bring-up, per-CPU state, scheduler locking, IPIs/TLB shootdown, limits | `kernel/src/{smp,sched,apic}.rs`, `tests/smp/` |
| [IRQ.md](IRQ.md) | PIC/APIC/IOAPIC, MSI/MSI-X, routing, polled fallbacks | `kernel/src/{irq,ioapic,msi,apic}.rs`, `tests/irq/` |
| [PLATFORM.md](PLATFORM.md) | PCIe ECAM/extended config/SR-IOV, VT-d/AMD-Vi identity and translation domains, ACPI objects, VBE/GOP→KMS handoff | `kernel/src/{pcie,iommu,msix,acpi_platform,display}.rs`, `tests/platform/`, `make test-platform` |
| [NETWORKING.md](NETWORKING.md) | e1000/virtio-net, IPv4/IPv6, TCP/UDP, DHCP/DNS/NTP, server sockets, netlink | `kernel/src/{net,e1000,virtio_net}.rs`, `tests/net/`, `tests/virtio/` |
| [PACKAGING.md](PACKAGING.md) | `.fpkg` v1 audit, metadata-v2/index design, repository and FFS2 install model, base/optional split, alpha release assets | `tools/mkpkg.py`, `tools/mkpkgindex.py`, `tests/pkg/`, `make test-pkg-host`, `make test-pkg`, `make test-pkg-repo` |
| [DRIVERS.md](DRIVERS.md) | block (ATA/AHCI/NVMe/virtio), USB (HID/hubs/3.x/storage), HDA audio, input | `kernel/src/{ata,ahci,nvme,virtio*,usb*,hda}.rs`, matching tests |
| [GRAPHICS.md](GRAPHICS.md) | framebuffer console, virtio-gpu KMS, GEM/PRIME/virgl, Vulkan probes | `kernel/src/{console,drm,frame}.rs`, `tests/{drm,gpu,vulkan}/` |
| [GRAPHICS_GPU.md](GRAPHICS_GPU.md) | native AMD/NVIDIA drivers, vendor-neutral GPU core, register simulator, physical bring-up checklist | `gpu/core/`, `kernel/src/drm_hw.rs`, `tests/gpu/native_test.py` |
| [DESKTOP.md](DESKTOP.md) | native desktop toolkit/shell, minimal Wayland core, theme, desktop IPC/clipboard | `user/desktop/`, `user/wayland/`, `tests/desktop/`, `tests/wayland/` |
| [BROWSER.md](BROWSER.md) | in-tree native browser, DOM/CSS/JS, TLS, HTTP/2, PNG, Blitz reference renderer | `user/browser/`, `third_party/tls`, `tests/browser/`, `tests/blitz/` |
| [COMPAT.md](COMPAT.md) | Firefox, GTK3/GTK4, external Linux binaries, NSS/profile status | `compat/`, `tests/firefox/`, `tests/gtk/` |
| [SHELL.md](SHELL.md) | native sh, job control, line editor/history, real dash/bash/zsh, plugins | `user/programs/sh.rs`, `kernel/src/pty.rs`, `tests/shell*/`, `tests/{zsh,plugins}/` |
| [USERLAND.md](USERLAND.md) | native programs, `svcd`/`svc`, `pkg`, native D-Bus, native IPC/terminal, OpenMail tooling | `user/programs/`, `user/dbus/`, `tests/{svcd,pkg,dbus}/` |
| [SECURITY.md](SECURITY.md) | credentials and permissions, address-space protections, seccomp, CSPRNG, known gaps | `kernel/src/{cred,random,linux}.rs`, `tests/security/` |
| [PERFORMANCE.md](PERFORMANCE.md) | measured native/Linux ABI, vDSO, batching, pipes, storage/network, methodology | `tests/perf/`, `tests/abi/`, `docs/measurements/` |
| [MEDIA.md](MEDIA.md) | provenance and non-claims for every README image, chart and QMP capture | `docs/media/`, `docs/media/perf/perf-data.csv`, `tools/perf_chart.py` |
| [ABI_PERFORMANCE.md](ABI_PERFORMANCE.md) | preserved A17/A13 native-vs-Linux ABI measurement history and raw before/after detail | `tests/abi/`, `tests/perf/` |
| [TOOLCHAIN.md](TOOLCHAIN.md) | native C/C++/Rust SDK (crt0, linker script, runtime subset, Rust target + `ferrum` crate, ELF guard) and the full in-guest Linux-ABI Clang/LLVM 18, C++17, Python 3.12, Node 18 and rustc 1.100 toolchain | `tools/ferrum-sdk/`, `tools/toolchain/`, `tests/sdk/`, `tests/toolchain/`, `make test-sdk`, `make test-sdk-guest`, `make test-toolchain` |
| [ROADMAP.md](ROADMAP.md) | verified gaps and next steps | this directory plus code |

`README.md` at the repository root is the short project overview. `AGENTS.md`
holds build and agent workflow rules; it is not a feature document.
`AGENT_LEDGER.md` is the preserved historical merge record.
`docs/measurements/` contains raw benchmark transcripts used by
[PERFORMANCE.md](PERFORMANCE.md), not narrative documentation.

## Test map

The boot suite in `tests/cases.txt` runs the kernel shell over serial on both
firmware paths. At this revision it contains 36 executed cases per firmware
(`make test` reports `36 passed, 0 failed` for BIOS and UEFI). It covers boot,
`selftest`, VFS/initrd files, native user programs, the package and service
entry points and shutdown. It does **not** cover every subsystem.

Run the matching gate for the area you change:

| Area | Gates |
|---|---|
| Core boot, images, fonts | `make test`, `make test-selftest`, `make verify`, `make test-fonts`, `python3 tools/font2rs.py --check` |
| Memory/SMP/IRQ | `make test-pmm`, `make test-pmm-ab`, `make test-smp`, `make test-irq` |
| Platform (PCIe/IOMMU/ACPI/display) | `make test-platform` |
| Filesystems | `make test-fs`, `make test-ffs2`, `make test-ffs2-rw`, `make test-ffs2-snap`, `make test-largefile`, `make test-4kn`, `tests/ffs2/run.sh` |
| Networking | `make test-net`, `make test-net-e1000e`, `make test-virtio-net`, `make test-ipv6`, `make test-ipv4-frag`, `make test-net-sockets`, `make test-tcp-server`, `make test-tcp-m4` |
| Linux ABI | `make test-linux`, `make test-threads`, `make test-aslr`, `make test-ptyjob`, `make test-dash-job`, `make test-evdev`, `make test-native-linux` |
| Native ABI/userland | `make test-nativeapi`, `make test-nativeabi`, `make test-nativedyn`, `make test-nativefork`, `make test-exec`, `make test-nativepty`, `make test-abi-perf`, `make test-pipe` |
| Evidence / media | `make test-larp`, `make test-status`, `make test-tui`, `python3 tools/perf_chart.py --check`, `docs/MEDIA.md` |
| Shell/services/packages | `make test-shell`, `make test-shelljobs`, `make test-shell-edit`, `make test-nativepty`, `make test-svcd`, `make test-pkg-host`, `make test-pkg`, `make test-pkg-repo`, `make test-bash-plugins`, `make test-zsh-module` |
| Desktop/Wayland | `make test-desktop`, `make test-settings-gui`, `make test-dm`, `make test-dm-hyprland`, `make test-dm-sddm`, `make test-dm-x11`, `make test-gnome`, `make test-de`, `make test-de-hyprland`, `make test-browser-desktop`, `make test-wayland`, `make test-libwayland`, `make test-wayland-native`, `make test-wayland-clipboard`, `make test-gui` |
| Browser/JS/compat | `make test-browser`, `make test-browser-tls`, `make test-browser-http2`, `make test-browser-native`, `make test-browser-native-abi`, `make test-browser-boa`, `make test-browser-img`, `make test-webview`, `make test-nativejs`, `make test-dom`, `make test-blitz`, `make test-blitz-host`, `make test-blitz-uefi`, `make test-gtk`, `make test-firefox` |
| Drivers/graphics | `make test-usb`, `make test-usb-storage`, `make test-usb-hub`, `make test-usb3`, `make test-virtio`, `make test-audio`, `make test-audio-alsa`, `make test-audio-session`, `make test-pulse`, `make test-drm`, `make test-gpu`, `make test-vulkan` |
| Security/performance | `make test-security`, `python3 tests/security/build_checks.py`, `make test-abi-perf`, `python3 tests/perf/run_bench.py` |

A test target that exists is not evidence that it passed. Record the command
and its result when you use it to support a document change.

## Keeping this directory current

- Change the code and its test first; then update the one document whose scope
  covers the behavior.
- Do not add a new document for a milestone or an agent. Add a section to the
  existing scope document.
- Do not duplicate syscall tables, limits or status lists in multiple
  documents; link to the owning document instead.
- When a claim becomes false, remove it. Keeping a stale paragraph is worse
  than leaving the gap unstated.

Run `make check-docs` after editing this directory. It verifies that relative
Markdown links resolve and that source comments do not point at a document
removed in the consolidation.
