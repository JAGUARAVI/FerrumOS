# FerrumOS

FerrumOS is a monolithic x86_64 operating system written from scratch in Rust.
It has its own BIOS and UEFI loaders, kernel, native system-call ABI, VFS and
FerrumFS2 filesystem, network stack, drivers, desktop, Wayland compositor,
browser and userland. A separate Linux x86_64 ABI layer runs real Linux ELFs,
including dynamic and PIE glibc binaries through an in-tree `ld.so`.

It is **not** a Linux distribution: there is no Linux kernel, GRUB, gnu-efi,
libc in the kernel or third-party kernel crate. QEMU is the test machine; the
target is real x86_64 hardware. No physical-hardware claim is made beyond the
firmware boot paths.

![FerrumOS desktop](docs/screenshot-desktop.png)

*The native desktop shell on the minimal `wl_shm`/xdg-shell compositor:
panel, launcher, taskbar, live terminal and application windows. Captured by
`make test-desktop`. See [docs/DESKTOP.md](docs/DESKTOP.md).*

## What works

| Area | State |
|---|---|
| Boot | BIOS MBR + stage2 and UEFI `BOOTX64.EFI` produce the same 128-byte handoff for a kernel linked at physical `0x01000000` (16 MiB) with a 64 MiB image+stack bound. |
| Kernel | Monolithic SMP kernel, 4 CPUs tested; buddy PMM (orders 0–24, per-CPU caches, 64 GiB design ceiling), slab heap, preemptive scheduler, GDT/IDT/TSS, LAPIC/PIT, ACPI. |
| Native ABI | `syscall` v2 (preferred) and `int 0x80` v1; numbers 0–82 (66 retired); vDSO v3 clock/identity page, batched `readv`/`writev`, registered poll sets. |
| Linux ABI | `syscall`/`sysret`, private PML4; static, dynamic and PIE glibc, in-tree `ld.so`, pthreads/futex/TLS, fork/exec/wait4/signals, demand-paged anonymous memory, COW fork, page cache, `/proc` and `/sys`, seccomp, io_uring, namespaces, PTY job control, bounded ASLR, QuickJS/Boa. |
| Storage | FerrumFS2 is the persistent `/disk` filesystem: COW metadata, crash-tested writes, snapshots, xattrs/ACLs, 300 MiB file test; ATA, AHCI, NVMe and virtio-blk; MBR/GPT including backup recovery; 512-byte and 4Kn sectors. |
| Networking | e1000 and virtio-net; ARP, IPv4, ICMP, UDP, DNS, DHCP, NTP, TCP client/server; IPv4 UDP/ICMP fragmentation and bounded reassembly; IPv6 loopback/link-local with NDP/SLAAC and a bounded external slirp path; native and Linux sockets; read-only netlink route dumps. |
| USB and input | xHCI HID keyboard/mouse/tablet, USB 2.0 hubs, USB 3.x SuperSpeed ports, BOT/SCSI storage and hotplug; PS/2 and virtio-tablet input. |
| Graphics/audio | Framebuffer console; virtio-gpu KMS, dumb buffers, GEM/PRIME, virgl clear; bounded Vulkan loader/ICD probe; Intel HDA playback with a small software mixer. |
| Desktop | Native Rust toolkit and shell on a bounded Wayland `wl_shm`/xdg-shell compositor, with a real `libwayland-client` proof; native D-Bus broker; clipboard. Not GNOME/KDE/Hyprland parity. |
| Browser | In-tree native-ABI browser with its own DOM, HTML/CSS engine and JS interpreter; rustls HTTPS, HTTP/2/HPACK, PNG. Blitz is a separate headless Linux-ABI reference renderer, not linked into the browser. |
| Fonts | Spleen 8x16 CP437 bitmap for the kernel console and native renderers (BSD-2-Clause); DejaVu/Noto/Droid scalable families staged under `/disk/fonts` with fontconfig aliases for GTK/Firefox. |
| Shell/userland | Native `sh` with pipelines, redirection, functions and interactive job control; real dash/BusyBox/bash/zsh through the Linux ABI; `svcd`/`svc`, `pkg`, coreutils-style programs. |
| Security | Classic DAC credentials and ACL-aware VFS checks, Linux capabilities, seccomp strict/filter, ChaCha20 CSPRNG, W^X user images, SMEP/SMAP, ABI gates, Linux ASLR M1. No KPTI, native ASLR/KASLR, IOMMU or verified boot. |

The detailed scope, limits and evidence for each area are in
[docs/README.md](docs/README.md).

![FerrumOS browser over HTTPS](docs/screenshot-browser-tls.png)

*The in-tree browser rendering an HTTPS page through the vendored `no_std`
rustls stack. `make test-browser-tls` covers trusted, wrong-name, untrusted,
expired and protocol-failure cases. See [docs/BROWSER.md](docs/BROWSER.md).*

## Quick start

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

make                # userland -> initrd -> kernel -> loaders -> two images
make run            # boot build/ferrum-bios.img (KVM when available)
make run-uefi       # boot build/ferrum-uefi.img with OVMF
```

The images are `build/ferrum-bios.img` and `build/ferrum-uefi.img`, each a
512 MiB sparse hybrid image containing a 64 MiB FAT32 ESP and a 384 MiB FFS2
`/disk` partition. `make` produces user programs, `build/initrd.img` (embedded
in the kernel), `build/kernel.bin`, the BIOS stages and `BOOTX64.EFI`.

Writing an image to a USB stick destroys the target device:

```sh
lsblk
sudo dd if=build/ferrum-bios.img of=/dev/sdX bs=4M conv=fsync status=progress
```

Secure Boot must be off; the images are unsigned. Host packages, firmware
paths, OVMF setup and hardware caveats are in
[docs/BUILDING.md](docs/BUILDING.md).

## A minimal tour

```text
ferrum:/# uname -a
ferrum:/# ls /disk
ferrum:/# run /bin/hello
ferrum:/# run /bin/browser about:ferrum
ferrum:/# linux /disk/bin/qjs -e 'print(1+1)'
ferrum:/# ffs2snap create /disk before-upgrade
ferrum:/# shutdown
```

The kernel shell is the boot console and runs as root. User programs are
normally started with `run <path>` or through `/bin/sh`; the `linux` command
starts a Linux-ABI program. Typing `gui` at the text console starts the
compositor and the native desktop; `make test-gui-shell` boots the shipped
image with the default QEMU machine (no virtio-gpu), types `gui`, and requires
the desktop in QMP pixels. See [docs/USERLAND.md](docs/USERLAND.md) and
[docs/SHELL.md](docs/SHELL.md).

## Architecture at a glance

```text
        BIOS firmware                         UEFI firmware
             │                                     │
   MBR stage1 -> stage2                  BOOTX64.EFI -> \kernel.bin
   E820/A20/VBE/RSDP/paging              GOP/RSDP/memmap/ExitBootServices
             └─────────────────┬───────────────────┘
                               ▼
             kernel at 0x01000000, RDI = BootInfo*
                               │
   vmm -> pmm/frame -> heap -> GDT/IDT/TSS -> PIC/PIT -> drivers
                               │
   VFS/initrd/FFS2 -> ACPI -> SMP -> network -> scheduler -> shell
                               │
        ┌──────────────────────┴──────────────────────┐
        │ native ring-3 (syscall/int 0x80)            │
        │ Linux ring-3  (syscall/sysret)              │
        └─────────────────────────────────────────────┘
```

The kernel is linked non-relocatably at 16 MiB. The Linux low user window is
`4..16 MiB`, and Linux task PML4s are built fresh rather than copying the
kernel's low huge page. Boot handoff details, init order, page-table layout and
the hard invariants are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Repository layout

```text
boot/                 BIOS stage1/stage2 and the freestanding UEFI loader
kernel/src/           no_std Rust kernel, drivers, VFS, native and Linux ABIs
kernel/src/ffs2_rw/   FerrumFS2 kernel write/COW/snapshot paths
kernel/src/linux_abi/ Linux ABI wire formats, dispatch models and helpers
user/                 freestanding Rust userland, desktop, Wayland, browser, Boa
ffs2/                 host FerrumFS2 core: format, mkfs, reader, fsck, writer
hostfs/               host editing/inspection of FerrumFS2 images
third_party/          vendored no_std rustls, Blitz reference renderer, Boa
compat/               Linux fixtures, Firefox/GTK probes and feasibility notes
tools/                image builders, initrd packer, QEMU harness, verifier
tests/                serial cases and subsystem gates
docs/                 this documentation set
Makefile              build and test orchestration
```

## Testing

```sh
make test          # harness selftest + BIOS + UEFI serial suites
make test-linux    # static/dynamic/PIE glibc, fdtable, IPC, memory probes
make test-threads  # glibc pthreads, clone/futex/TLS
make test-aslr     # Linux stack/mmap/PIE/ld.so randomization
make test-fs       # FFS2/FFS2 mount, FAT32, AHCI/NVMe
make test-ffs2     # FFS2 read-only + kernel COW write/crash + snapshots
make test-net      # e1000, ping, HTTP, DNS
make test-ipv4-frag # IPv4 fragment/reassembly self-test + slirp
make test-smp      # AP bring-up and -smp 1/4
make test-fonts    # console table, font licenses, families and aliases
make test-gui-shell # boot shipped image, type gui, require desktop pixels
make test-desktop  # desktop toolkit/shell, QMP pixels and input
make test-browser  # browser HTML/CSS/links/scrolling/screenshot
```

`make help` lists every target. The harness is
[`tools/test_qemu.py`](tools/test_qemu.py); serial cases live in
`tests/cases.txt`, and the harness options are documented in
[`tests/README.md`](tests/README.md). All suites run under QEMU TCG here; this
workspace has no `/dev/kvm`.

## Current limits

- No KPTI, native ASLR/KASLR, stack canaries, IOMMU or verified boot. Linux
  ASLR M1 is bounded; Secure Boot is off.
- No swap or reclaim-to-disk; the ELF loader is eager and the page cache is
  bounded by usable RAM at 32 MiB minimum to a 192 MiB ceiling.
- Ring-3 tasks are pinned to the BSP; Linux-task SMP and scheduler
  load-balancing are absent.
- The Linux ABI answers `ENOSYS` for 32 dispatch entries, including BPF, perf,
  userfaultfd, pkeys, Landlock, fanotify, ptrace and the new mount API; the
  live list is `kernel/src/linux.rs` and `tests/linux/syscall-matrix.tsv`.
- FFS2 lacks quotas, LSM labels, online fsck/repair, writable snapshots and
  reflink. The VFS node cache grows geometrically to `MAX_NODES` (2^18) and
  names are the full FFS2 255 bytes; there is no 1024-node/64-byte cap any
  more.
- IPv4 fragmentation/reassembly is bounded to 8192 bytes and four slots; no
  PMTUD/DF. IPv6 external routing, MLD and DHCPv6/RDNSS are incomplete; the
  network stack is IPv4-first and polled. `traceroute` is not possible yet:
  the stack never generates ICMP Time Exceeded and ignores inbound TTL.
- USB/AHCI/NVMe/GPU coverage is QEMU-first; there is no physical-hardware
  validation claim.
- The desktop is a native M1, not GNOME/KDE/Hyprland. Native desktop/browser
  text is the 8x16 CP437 bitmap; GTK/Firefox use the staged scalable fonts.
  X11/XWayland, GBM/EGL, dmabuf, IME, accessibility and multi-output are
  absent.
- Firefox `firefox-bin --version` runs on the tested BIOS + virtio-blk + FFS2
  and BIOS + ATA paths, and `about:blank` maps a real non-headless Wayland
  toplevel with the level-3 content sandbox live (`Seccomp: 2`,
  `NoNewPrivs: 1`). A multi-process local page does not paint yet, so the
  page-in-window gate is red; Zen has not run. The browser is not
  Firefox/SpiderMonkey.
- The serial console and kernel shell are an unauthenticated root console.
  Do not run untrusted binaries where data matters.

See [docs/ROADMAP.md](docs/ROADMAP.md) for the verified gap list.

## Documentation

Start at [docs/README.md](docs/README.md). The owning documents are:

| Document | Contents |
|---|---|
| [ARCHITECTURE](docs/ARCHITECTURE.md) | boot, init, memory, scheduler, syscalls, VFS, invariants |
| [BUILDING](docs/BUILDING.md) | toolchain, targets, image layout, fonts, firmware, test performance |
| [SYSCALL_ABI](docs/SYSCALL_ABI.md) | native call numbers, structures, vDSO, poll sets |
| [LINUX_ABI](docs/LINUX_ABI.md) | Linux process/fd/IPC/procfs/seccomp/io_uring surface |
| [FILESYSTEM](docs/FILESYSTEM.md) | VFS, FFS2, snapshots, FAT32, 4Kn, hostfs |
| [MEMORY](docs/MEMORY.md) | PMM, frame DB, heap, demand paging, page cache |
| [SMP](docs/SMP.md) / [IRQ](docs/IRQ.md) | multicore and interrupt routing |
| [NETWORKING](docs/NETWORKING.md) | drivers, IPv4/IPv6, sockets, DHCP/DNS/NTP, netlink |
| [DRIVERS](docs/DRIVERS.md) | block, USB, audio and input drivers |
| [GRAPHICS](docs/GRAPHICS.md) | framebuffer, DRM/KMS, GEM/PRIME, Vulkan |
| [DESKTOP](docs/DESKTOP.md) | native desktop and minimal Wayland compositor |
| [BROWSER](docs/BROWSER.md) | in-tree engine, TLS, HTTP/2, Blitz |
| [COMPAT](docs/COMPAT.md) | Firefox, GTK, external Linux binaries |
| [SHELL](docs/SHELL.md) / [USERLAND](docs/USERLAND.md) | shell, services, packages, D-Bus |
| [SECURITY](docs/SECURITY.md) | credentials, seccomp, protections, gaps |
| [PERFORMANCE](docs/PERFORMANCE.md) | measured ABI, vDSO, batching, storage/network |
| [ROADMAP](docs/ROADMAP.md) | what is still missing |

## License and third-party notices

Project text, build tooling and the UEFI loader are MIT-licensed; see
[LICENSE](LICENSE).

The kernel and native binaries embed the Spleen 8x16 IBM CP437 bitmap
(`kernel/src/font.rs`, generated by `tools/font2rs.py` from
`system/fonts/spleen-8x16-ibm-437.bdf`). Spleen is distributed under the
BSD-2-Clause license, so the combined kernel/native binaries are not
GPL-encumbered. The scalable fonts under `system/fonts/` (DejaVu, Noto, Droid
Sans Fallback) keep their own permissive licenses; the complete notices are in
`system/fonts/licenses/` and the third-party section of `LICENSE`. The MIT
grant covers the original FerrumOS source and does not relicense font data.
See `system/fonts/README.md` and [docs/BUILDING.md](docs/BUILDING.md).

The UEFI loader contains no third-party code: `boot/uefi/efi.h` was written for
this project from the UEFI specification. No EDK2, no gnu-efi, no libc.
