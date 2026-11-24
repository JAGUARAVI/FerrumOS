# FerrumOS

A monolithic x86_64 operating system kernel written from scratch in Rust, with
a from-scratch BIOS bootloader, a from-scratch UEFI loader, its own system-call
ABI, a persistent FFS2 filesystem, its own e1000/TCP/IP stack, a graphical
desktop and browser, a native Rust Wayland compositor, and a Linux x86_64 ABI
layer that runs real static Linux ELFs natively. No Linux kernel, no GRUB, no `gnu-efi`, no libc in the kernel,
no third-party crates.

![FerrumOS shell after boot](docs/screenshot.png)


*Real QEMU screenshot taken from this tree (BIOS path, 1024x768 linear
framebuffer). The banner, memory accounting, heap, timer, VFS, ACPI and
scheduler lines are printed by the kernel during boot; reproduce it with
`make screenshot`. More captures: [docs/SCREENSHOTS.md](docs/SCREENSHOTS.md).*

![FerrumOS browser rendering an HTTP page](docs/screenshot-browser.png)

*The ring-3 browser after a real `GET / HTTP/1.1` through the e1000/TCP stack:
CSS cards, 2x headings, links, status bar (`HTTP 200 OK`) and the page title
`BROWSER-HTTP-OK`. Reproduce with `make test-net` and
`run /bin/browser http://10.0.2.2:8000/`.*

![FerrumOS browser over verified HTTPS](docs/screenshot-browser-tls.png)

*HTTPS in the same browser, using the vendored no_std rustls 0.23 stack with
WebPKI roots, SNI, hostname/chain/validity verification and ALPN http/1.1.
The `make test-browser-tls` gate proves TLS 1.3/1.2, trusted/wrong-name/
untrusted/expired certificates, redirects and downgrade refusal; it is not an
independent security audit. See [docs/BROWSER_TLS.md](docs/BROWSER_TLS.md).*

![FerrumOS desktop](docs/screenshot-gui.png)

*The graphical desktop under UEFI at 1280x800. This exact frame is
`build/gui-03-run-hello-uefi.png`, captured by the automated desktop test
after typing `help` and `run /bin/hello` into the terminal: top bar with live
RAM/CPU/clock, dock, terminal with the captured child output, file browser
showing real VFS entries, and the mouse cursor. The desktop is a ring-3
program drawing straight into the linear framebuffer. A BIOS-mode shot is in
[docs/screenshot-gui-bios.png](docs/screenshot-gui-bios.png).*

![Native FerrumOS Wayland compositor](docs/screenshot-wayland-native.png)

*The native-ABI `wl_shm`/xdg-shell compositor and its Rust wire client:
AF_UNIX/`SCM_RIGHTS`, memfd pools, `mmap_fd` shared memory, DRM dumb-buffer
scanout and evdev input, all through `int 0x80`. `make test-wayland-native`
also serves a real Linux-ABI `libwayland-client`; this is a minimal compositor
core, not Weston/Sway/Hyprland or a GTK desktop. See
[docs/WAYLAND.md](docs/WAYLAND.md).*

![FerrumOS native Wayland desktop](docs/screenshot-desktop.png)

*The native Wayland desktop M1: a Rust `wl_shm`/xdg-shell shell with the
Ferrum panel and clock, menu, taskbar, a live text console and live Clock and
About windows. Pointer drag/focus/raise, titlebar move, resize/maximize,
keyboard input and close are QMP-tested by `make test-desktop`. The About
window states the honest scope: no GPU/EGL, clipboard or X11. See
[docs/DESKTOP.md](docs/DESKTOP.md).*

![FerrumOS About window](docs/screenshot-desktop-about.png)

*The About window reports the native ABI, Wayland `xdg-shell` + `wl_shm`, CPU
compositing, display size, tasks, memory, uptime and clock. It is a real
client of the native compositor, not a framebuffer mock.*

## What it does today

* Boots on **BIOS** (MBR → stage2) and **UEFI** (PE32+ `BOOTX64.EFI`) firmware,
  from the *same* 512 MiB sparse hybrid disk image.
* Runs a **preemptive SMP kernel** (4 CPUs tested): 64 GiB identity map,
  16 MiB kernel base, NX/SMEP/SMAP, bitmap physical allocator, slab heap,
  GDT/IDT/TSS, LAPIC/APIC timers and IPIs in SMP mode, 8259 PIC + PIT on one CPU.
* Runs **ring-3 ELF programs** loaded from an embedded initrd, with system
  calls over `int 0x80`, a per-process address space, `brk`/`mmap` and pipes.
* Mounts a **persistent FFS2** over ATA bus-master DMA (with PIO fallback) at `/disk`; files written there
  survive reboot (`make test-fs`). ATA, PCI, e1000, PS/2 and the framebuffer
  drivers are all Rust.
* Has a working **IPv4 stack**: ARP, ICMP, UDP, DNS A, TCP client and socket
  syscalls; `make test-net` proves ping, HTTP and DNS end-to-end.
* Runs **native Linux binaries**: a real `ET_EXEC` at `0x400000`, a static
  glibc program, a **dynamically linked glibc program**, and a **default-PIE
  glibc program** through the in-tree ld.so all run and exit 0, including
  64 MiB anonymous and file-backed **high mmap** above 4 GiB, and **glibc
  pthreads** with clone/futex/TLS run four threads (`make test-linux`,
  `make test-threads`, [docs/LINUX_ABI.md](docs/LINUX_ABI.md)).
* Runs a real **ES2020 JavaScript engine**: a static 2.17 MiB QuickJS binary
  evaluates classes, BigInt, generators, typed arrays and promise microtasks
  through the Linux ABI (`python3 tests/javascript/qjs_test.py`). It is not
  embedded in the in-tree browser yet.
* Ships a **graphical browser** in ring 3, 100% native FerrumOS ABI Rust with
  its own DOM, HTML/CSS engine and JavaScript interpreter (Blitz is only a
  separate Linux-ABI reference renderer, never linked into this browser). It
  renders local and HTTP pages with its own HTML tokenizer, CSS cascade and
  layout engine, and executes page `<script>` with a compact no-alloc
  **native JavaScript engine** (closures, prototypes, classes, timers,
  events, `document.write`, `document.title`, and `getElementById` setters).
  It is not SpiderMonkey/V8: no external scripts or full DOM/Web APIs.
* Runs a **graphical desktop** (`gui` at the shell): a window manager with a
  terminal, file browser, monitor and about box, drawn directly into the
  framebuffer and driven by PS/2 or virtio-tablet absolute pointer and
  keyboard events ([docs/INPUT.md](docs/INPUT.md)). It is covered by its own
  end-to-end test (`make test-gui`, `make test-gui-uefi`).
* Runs a **native Wayland desktop M1** (`/bin/desktop`): a Rust `wl_shm`/
  xdg-shell client toolkit and shell with wallpaper, panel/clock, launcher,
  taskbar and live Text/Clock/About toplevels. Focus/raise, titlebar drag,
  resize/maximize, keyboard and close are QMP-tested by `make test-desktop`;
  it is not GTK/Qt, GNOME/KDE, X11 or a GPU compositor.
* Has a **shell** with history, a **serial console** and a **framebuffer
  console** (Spleen 8x16 CP437 font), PS/2 keyboard and mouse, RTC, and ACPI
  poweroff/reset.
* Carries **microbenchmarks** and a `selftest` that exercises exceptions,
  the allocator, the VFS, the timer, ring-3 loading and task kill/reap.

It is a from-scratch system, not a Linux distribution: see
[Limitations](#limitations) for the honest list of what is still missing.

## Quick start

```sh
# 1. build everything (userland, initrd, kernel, loaders, two disk images)
make

# 2. boot it
make run          # BIOS, QEMU, KVM when available, 1 GiB RAM
make run-uefi     # UEFI, QEMU + OVMF, 1 GiB RAM

# 3. run the serial test suites
make test
```

You land in the kernel shell over serial and the graphical console:

```
ferrum:/# help
ferrum:/# run /bin/hello
ferrum:/# bench
ferrum:/# selftest
```

Prerequisites and troubleshooting are in [docs/BUILDING.md](docs/BUILDING.md).

### Writing the image to a USB stick

The image is a plain raw disk image with a valid MBR *and* a FAT32 EFI System
Partition, so one stick boots BIOS and UEFI machines:

```sh
# DESTROY THE RIGHT DEVICE. Check it twice with lsblk.
# /dev/sdX must be the whole stick, not a partition (/dev/sdX1 is wrong).
sudo dd if=build/ferrum-bios.img of=/dev/sdX bs=4M status=progress conv=fsync
sync
```

* **Disable Secure Boot** in the firmware setup. The loaders are unsigned; a
  machine with Secure Boot enforced will refuse to run them.
* Most machines need the **UEFI boot entry** ("UEFI: <stick>") rather than the
  legacy/CSM entry. Both work; the UEFI path is the better-tested one on
  modern laptops.
* Full instructions, safety notes and what to expect on real hardware:
  [docs/HARDWARE.md](docs/HARDWARE.md).

## Feature matrix

| Area | State |
|------|-------|
| BIOS boot (MBR + stage2 → long mode) | working |
| UEFI boot (BOOTX64.EFI, GOP, RSDP, EBS) | working |
| 64 GiB identity map (2 MiB pages below 8 GiB, 1 GiB above), high-half kernel stacks | working |
| NX, SMEP, SMAP, WP | working |
| Physical memory: buddy PMM (orders 0–24, per-CPU page caches), 64 GiB design ceiling (12 GiB tested), 4–16 MiB Linux window reserved | working |
| Kernel heap: 8 slab caches + contiguous large allocations | working |
| GDT/TSS/IDT, exceptions, IRQs, PIC remap, PIT 1000 Hz | working |
| Preemptive scheduler, 32 priorities, O(1) selection | working |
| Kernel threads + ring-3 user tasks, `fork`-less spawn/wait/kill | working |
| Native syscalls (`int 0x80`), numbers 0–82 (66 retired) | working — sockets 33–38, mounts 39–41, rename 42, clipboard 43–44, file metadata 45–53, shell/exec 54–57, ioctl/PTY/session/wait 58–67, AF_UNIX/SCM_RIGHTS/memfd/mmap_fd/poll 68–76, vDSO v3 clock/readv/writev 77–79, registered poll sets 80–82 |
| Linux x86_64 ABI (`syscall`/`sysret`, private low PML4) | working — static/dynamic/PIE ET_EXEC, fork/exec/wait4/signals, anonymous demand paging + COW fork, bounded ASLR M1, epoll LT/ET/one-shot, signalfd/openat2/clone3/pidfd_getfd, strict seccomp, AF_INET TCP/UDP and IPv6 loopback (`AF_INET6`), high mmap, ld.so; Firefox `--version` runs |
| Native ELF64 static loader (`ET_EXEC` only) | working |
| VFS: initrd (read-only) + writable `/tmp` + persistent `/disk` | working |
| Anonymous pipes, fd plumbing to children | working |
| Framebuffer console with ANSI subset + Spleen 8x16 CP437 font | working |
| Serial console (COM1), serial input | working |
| PS/2 keyboard (set 1) + PS/2 mouse + virtio-tablet absolute pointer | working |
| RTC (CMOS), ACPI S5 poweroff, reset | working |
| Shell with history, redraw, `^C`/`^L` | working |
| Shell scripts (static dash/BusyBox via Linux ABI) | working — pipelines, redirection, external commands, variables/functions; native interactive job control, arrow-key line editing and persistent history merged ([docs/SHELLS.md](docs/SHELLS.md)) |
| Benchmarks, `selftest`, `dmesg`, `ps` | working |
| Graphical desktop (window manager, terminal, files, monitor, about) | working — native `ferrum-desktop` (Ferrum Nocturne, real PTY terminal) plus legacy ring-3 `gui`, `make test-desktop` |
| Native Wayland desktop M1 | working — `/bin/desktop` on the native `wl_shm`/xdg-shell compositor: panel, clock, menu, taskbar, three toplevels, drag/focus/raise/resize/maximize, keyboard; `make test-desktop` |
| Desktop IPC | native D-Bus M1 broker/client (`dbusd`/`dbus`), EXTERNAL auth, names, routed calls/errors, signals, matches and UNIX_FD; `make test-dbus` (80 checks BIOS+UEFI); not libdbus/GLib/logind |
| Wayland compositor/client | working — native AF_UNIX/SCM_RIGHTS/memfd/mmap_fd/DRM/evdev compositor, Rust wire client, real libwayland-client; no GBM/EGL/dmabuf/layer-shell/clipboard/X11 |
| Graphical browser (native DOM/HTML/CSS/JS, file://, HTTP/1.1, HTTPS, HTTP/2) | working — `run /bin/browser`; own DOM arena, forgiving HTML/CSS flex engine and Rust JS (closures/prototypes/timers/events); rustls/WebPKI HTTPS; native HTTP/2/HPACK with ALPN fallback; `test-browser-native`, `test-browser-tls`, `test-browser-http2` |
| SMP | M1 working — xAPIC AP bring-up (up to 4 APs), per-CPU GDT/TSS/LAPIC/idle, global run queue, IPI/TLB shootdown, `-smp 1/4` BIOS+UEFI tested; ring-3 BSP-pinned |
| Disk driver / persistent storage | working — Rust ATA/AHCI/NVMe + FFS2 `/disk`, >256 MiB files, COW snapshots; FAT32 also mounts |
| Symlinks / hard links | working — memfs and FFS2; FAT32 returns `EOPNOTSUPP`; Linux `symlink*`/`readlink*`/`link*`/`lstat`/`statx` and shell `ln`/`readlink`/`ls -l` ([docs/LINKS.md](docs/LINKS.md)) |
| FerrumFS2 mount + COW write (M1) | working — read-only and read-write mounts on ATA/AHCI/NVMe; write/truncate/create/mkdir/rename/unlink/rmdir/symlink/link with crash-tested COW metadata ([docs/FFS2_KERNEL.md](docs/FFS2_KERNEL.md)) |
| NVMe / AHCI block access | working — polled `nvme` / `ahci` shell commands; also mountable filesystem volumes |
| Networking | working — poll-mode e1000: ARP, IPv4, ICMP, UDP, DNS A, TCP client/server, DHCP/NTP; native sockets 33–38 and Linux AF_INET TCP/UDP; IPv6 `::1` ICMPv6/UDP/TCP + Linux `AF_INET6` loopback, no external IPv6 |
| USB HID + mass storage | working — xHCI HID keyboard/mouse/tablet and BOT/SCSI `usb0` storage (FAT32/GPT/FFS2) on root ports and USB 2.0 hubs; hotplug HID/storage, EBUSY for mounted removal; no SuperSpeed hubs/UAS |
| Native Firefox / Zen | Firefox 160.0.1 `--version` passes; no page/window/PNG yet. ATA bus-master DMA is active and the old `ata::insw` PIO stall is gone; the sampled page-command hot path is FFS2 commit metadata (`ffs2_rw::commit::refcount_items`). No EOPNOTSUPP was observed, guest NSS open is still unproven, and Zen has not run |
| Dynamic linker (ld.so, PIE, high mmap) | working — Linux ABI, `make test-linux` |
| Threads/futex (glibc pthreads) | working — `make test-threads` |
| JavaScript runtime (QuickJS ES2020 / Boa ES2024) | working via Linux ABI — 2.17 MiB / 3.93 MiB static |
| Signals/epoll / desktop IPC | signals, epoll LT/ET/one-shot working; native Wayland compositor + desktop shell working; D-Bus M1 broker/client and GTK3/GTK4 demo windows pass on the shipped compositor; X11/WebKit/EGL no |
| Audio | Intel HDA playback M1 (`/dev/audio`, WAV-captured tone); no ALSA/Pulse/mic/mixer/hotplug |
| Package/userland tools | native local `.fpkg` install/list/remove; `id`/`whoami`/`df`/`free`/`ps`/`ifconfig`/`mount`/`wc`/`head`/`grep` and more |
| ASLR, KPTI, swap | bounded Linux ASLR M1; KPTI and swap are not implemented |
| Secure Boot signed images | no |

## Architecture at a glance

```
                 BIOS firmware                     UEFI firmware
                      │                                  │
              MBR (LBA 0, stage1)               \EFI\BOOT\BOOTX64.EFI
                      │                                  │
            stage2 (LBA 1..64)                  loads \kernel.bin from ESP
      E820 · A20 · VBE · RSDP · paging          GOP · RSDP · memmap · EBS
                      │                                  │
                      └──────────┬───────────────────────┘
                                 ▼
                    kernel at physical 0x1000000, RDI = BootInfo*
                                 │
        ┌────────────────────────┴────────────────────────┐
        │                   kernel (ring 0)               │
        │                                                 │
        │  serial → vmm(8 GiB) → pmm → console → heap     │
        │  GDT/IDT/TSS → PIC/PIT → kbd/serial/mouse       │
        │  VFS (initrd+/disk) → ACPI → net → scheduler    │
        │  Linux low-window loader → shell                │
        │  ┌──────────────┐   int 0x80   ┌─────────────┐  │
        │  │ shell / ksh  │◄────────────►│ user tasks  │  │
        │  │ kernel task  │   pipes/fds  │ (ring 3 ELF)│  │
        │  └──────────────┘              └─────────────┘  │
        └─────────────────────────────────────────────────┘
                                 │
                    framebuffer + COM1 (mirrored text)
```

Deeper detail — boot handoff structure, page-table layout, scheduler states,
syscall path, VFS, invariants — is in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Repository layout

```
boot/                 BIOS stage1 (MBR) and stage2; UEFI loader in boot/uefi/
  stage1.S            512-byte MBR: LBA 1..64 → 0x8000, then jump
  stage2.S            A20, E820, kernel load, VBE, RSDP, page tables, long mode
  uefi/loader.c       freestanding PE32+ UEFI application
  uefi/efi.h          minimal UEFI protocol definitions
kernel/               no_std Rust kernel (x86_64-unknown-none, static @ 0x1000000)
  src/main.rs         boot sequence, subsystem init order
  src/vmm.rs pmm.rs heap.rs    memory
  src/sched.rs        tasks, queues, context switch
  src/syscall.rs      the syscall table
  src/elf.rs user.rs  address spaces and ELF loading
  src/vfs.rs pipe.rs  filesystem and IPC
  src/ffs2.rs ffs2_rw/ ata.rs diskfs.rs  persistent FFS2 filesystem
  src/e1000.rs net.rs pci.rs         networking
  src/linux.rs linux_abi/            native Linux ABI layer
  src/console.rs font.rs (Spleen 8x16 CP437) serial.rs keyboard.rs mouse.rs input.rs
  src/acpi.rs pit.rs pic.rs rtc.rs gdt.rs idt.rs cpu.rs
  src/shell.rs bench.rs
  linker.ld           0x1000000, 512 KiB boot stack, 64 MiB bound
user/                 freestanding Rust userland
  userlib.rs          syscall wrappers, print macros, process entry
  programs/*.rs       shell, browser, coreutils, probes and demos
  gui/*.rs            legacy ring-3 desktop: window manager, apps, icons, terminal
  desktop/            native Wayland toolkit, shell, panel, launcher and demos
  wayland/            native/Linux-ABI compositor, wire client, DRM and evdev
  build.sh            rustc per program + ELF validation
  user.ld             split R+X and RW PT_LOADs at USER_BASE + 4 MiB (W^X)
  validate.sh         static ET_EXEC checks
tools/                build and test tooling (Python 3 + shell)
  build_boot.sh       stage1/stage2
  build_uefi.sh       BOOTX64.EFI
  mkinitrd.py         pack build/user into build/initrd.img
  mkdisk.py           hybrid MBR + ESP image
  test_qemu.py        serial test harness (BIOS/UEFI, screenshots)
  verify_image.sh     static image-layout checker
  font2rs.py          generate kernel/src/font.rs from a PSF/BDF font
tests/cases.txt       serial test cases consumed by tools/test_qemu.py
docs/                 ABI and design documents (this set)
Makefile              everything above, wired together
```

## Building

`make` runs, in order: userland → initrd → kernel → BIOS stage1/stage2 → UEFI
loader → 64 MiB FAT32 ESP → two 512 MiB sparse disk images.

| Artifact | Path |
|----------|------|
| user programs | `build/user/*.elf` |
| initrd | `build/initrd.img` (embedded in the kernel with `include_bytes!`) |
| kernel flat binary | `build/kernel.bin` |
| loaders | `build/stage1.bin`, `build/stage2.bin`, `boot/uefi/BOOTX64.EFI` |
| ESP | `build/efi-fat.img` (64 MiB FAT32) |
| disk images | `build/ferrum-bios.img`, `build/ferrum-uefi.img` (512 MiB sparse) |

```sh
make help         # target list
make clean        # remove generated binaries and images
make distclean    # also remove kernel/target and build/
make verify       # static check: MBR, partition, kernel placement, ESP contents
```

Exact package names per distribution: [docs/BUILDING.md](docs/BUILDING.md).

## Testing

```sh
make test              # harness selftest + BIOS + UEFI
make test-smp          # MADT/AP bring-up, -smp 1/4 BIOS+UEFI, IPIs/TLB
make test-selftest     # harness only, mock guest, no QEMU
make test-bios         # build/test-bios.log + build/test-bios.ppm
make test-uefi         # build/test-uefi.log + build/test-uefi.ppm
make test-fs           # FFS2 write -> reboot -> read (BIOS/IDE)
make test-4kn          # 4Kn GPT/MBR + 4K-BPB FAT32 + 4K-block FFS2 (q35 NVMe)
make test-net          # e1000 + ping + HTTP + DNS over a serial socket (TCG)
make test-linux        # fixture + static/dynamic/PIE glibc + ld.so (TCG)
make test-threads      # glibc pthreads: clone/futex/TLS/condvar
python3 tests/javascript/qjs_test.py  # real QuickJS ES2020 via Linux ABI
python3 tests/javascript/boa_test.py  # real Boa ES2024 via Linux ABI
make test-usb          # xHCI + HID keyboard/mouse, no-USB boot
python3 tests/nvme/nvme_test.py --mode bios --lba64  # NVMe read/write/64-bit LBA
python3 tests/ahci/ahci_test.py  # AHCI SATA read/write + host verification

```

`make test-linux` additionally needs `gcc` with static and dynamic libc
development files; it builds the glibc probes on the host and injects them,
`ld-linux-x86-64.so.2` and `libc.so.6` into a temporary FFS2 image. The
freestanding fixture is built by the kernel target itself.


`tools/test_qemu.py` boots the image, connects to a unix-socket serial port
(`wait=on`, so no boot output is lost), waits for the `ferrum:/#` prompt, sends
each command from `tests/cases.txt`, asserts the attached `expect:` regexes,
fails on any kernel panic marker, and finally asks the QEMU monitor for a
screendump which it validates (P6, exact raster size, not blank). Each run
takes roughly 10–60 s under TCG.

Last recorded run in this tree (QEMU TCG, `-M pc`/`q35`, `-cpu max`; the VM
host has no `/dev/kvm`):

| Suite | Result |
|-------|--------|
| BIOS (`ferrum-bios.img`) | 36 passed, 0 failed, 0 skipped — RESULT: PASS |
| UEFI (`ferrum-uefi.img`, OVMF) | 36 passed, 0 failed, 0 skipped — RESULT: PASS |
| FFS2 persistence (`make test-ffs2`) | PASS read-write COW, crash matrix, snapshots, host-write-back |
| NVMe (`tests/nvme/nvme_test.py`) | PASS info/selftest/write, 64-bit LBA, no-device boot |
| AHCI SATA (`tests/ahci/ahci_test.py`) | PASS IDENTIFY/read/write, host-side LBA 2 verification |
| Network (`make test-net`) | PASS ping, HTTP `FERUM-NET-OK`, DNS A |
| Linux ABI (`make test-linux`) | PASS fixture + static glibc + dynamic ET_EXEC + PIE + high mmap, all exit 0 |
| Linux threads (`make test-threads`) | PASS 4 pthreads × 10,000 increments + TLS + condvar + timedwait, exit 0 |
| SMP (`make test-smp`) | PASS 4 CPUs online BIOS+UEFI, per-CPU timers, TLB shootdown 3/3 acks, marked workers on every CPU; `-smp 1` regressions PASS |

The cases cover `help`, `uname`, `cpuinfo`, `mem`, `run /bin/hello`,
`run /bin/bench`, `ls`, `cat /etc/motd`, `selftest`, `ps`,
`run /bin/apitest` (sysinfo, framebuffer map, mmap, pipes, readdir, stat, RTC,
`ps`, random, input poll, spawn+pipe+wait, VFS write syscalls — **13/13 checks
pass**, ending in `APITEST OK`) and `shutdown`. Raw transcripts: `docs/measurements/selftest.txt` and the
`build/test-*.log` files from your own run.

The desktop has its own end-to-end test, separate from the serial suite
because it is interactive and owns the screen:

```sh
make test-gui        # legacy GUI, BIOS (1024x768)
make test-gui-uefi   # legacy GUI, UEFI (1280x800)
make test-desktop    # native Wayland desktop: QMP pixels/input
make test-wayland-native  # native AF_UNIX/SCM_RIGHTS/memfd/DRM/evdev/poll
make test-libwayland      # real Linux-ABI libwayland-client
make test-browser-tls     # rustls HTTPS certificate matrix
make test-browser-http2   # native HTTP/2 framing/HPACK, ALPN/fallback, QEMU
make test-browser-native  # native DOM/CSS/JS engine + ABI guard |
make test-browser-native-abi  # static native ABI, no Blitz/GTK/Linux deps
make test-largefile       # 300 MiB FFS2 file + host fsck/persistence
make test-audio           # Intel HDA WAV capture
make test-pkg             # .fpkg install/list/remove
make test-dbus            # native D-Bus broker/client/selftest
make test-shell-edit      # native sh line editor + persistent history
make test-ipv6            # ::1 ICMPv6/UDP/TCP + AF_INET6
```

`user/gui/test_gui.py` boots the image, drives the desktop through the QEMU
monitor with synthetic PS/2 mouse and keyboard input, and asserts on both
pixels and text. The browser test uses the virtio-tablet absolute path
instead (QMP `input-send-event`); see [docs/INPUT.md](docs/INPUT.md). It checks that the desktop is richly coloured with the amber
theme and a gradient wallpaper, that the mouse cursor moves, that `help`
appears in the terminal, that `run /bin/hello` runs in a child process whose
piped output is captured (and mirrors it to serial with `dump`), that the
Files window takes focus, that Monitor and About open, that Escape dismisses
a window, and that `Ctrl+Q` exits the desktop with status 0. Screenshots land
in `build/gui-0N-<step>-{bios,uefi}.png`. Both variants passed under KVM before
the migration to this TCG-only host; the BIOS run produced
[docs/screenshot-gui-bios.png](docs/screenshot-gui-bios.png) and the UEFI run
the image above. Under TCG the desktop pixel checks still pass, but the
harness's burst serial input can deliver only the first character; typing one
character at a time works (`build/gui-slow-serial-typing.png`). The browser
test below drives input event-by-event and passes under TCG, so use it as the
current interactive GUI regression.

`make gui` is the lighter interactive check: it boots, runs `gui`, sleeps
3 seconds and saves `build/gui.ppm` / `build/gui.png`.

There is also a ptrace-based host harness for userland binaries,
`user/tests/smoke.sh` (needs `build/initrd.img`), which checks each program's
exit code and output against an emulated syscall ABI.

## Performance

Measured, not estimated. Sample numbers from this machine (AMD Ryzen 9 8945HS,
QEMU 11.1.2, `-M q35`, 1 vCPU (`-smp 1`), KVM). Re-run `make run` → `bench`
to reproduce; performance is unchanged by a larger `-smp` because only the
BSP schedules.

| Kernel benchmark | KVM (median of 17 runs) | TCG (`-cpu max`) |
|------------------|------------------------|------------------|
| `kmalloc`/`kfree` round trip | ~10 ns/op (4.2M cycles / 100k ops) | ~79 ns/op |
| 4 MiB fill (`rep stosb`) | 3.6 – 48.7 GiB/s, ~21 GiB/s median | ~0.9 GiB/s |
| 4 MiB copy (`rep movsb`) | 4.2 – 36.6 GiB/s, ~11.5 GiB/s median | ~0.6 GiB/s |
| Context switch (yield loop, 2 tasks) | ~12.8 M switches/s | ~4.0 M switches/s |
| Kernel-side boot | ~50 ms | ~50 ms (mostly the fixed 50 ms TSC calibration) |

Userland measurements (`run /bin/bench`, KVM): `getpid` round trip **~298
cycles/call** (~13.3 M calls/s), `brk` granted 8 MiB in one call, and an 8 MiB
write+read pass at **~923k cycles/MiB**.

Native-vs-Linux ABIs are measured separately with matched `rdtsc` loops:
`tests/perf/run_bench.py`, results in `tests/perf/results/`, analysis in
[docs/ABI_PERFORMANCE.md](docs/ABI_PERFORMANCE.md). On TCG the Linux path was
optimized by removing per-call heap allocation: open/close **−45%**, 1-byte
write **−38%**, 64-byte write **−23%**, read **−27%**, `clock_gettime`
**−37%**, with native controls flat. These are TCG guest cycles, not hardware
latency; the doc states that explicitly. The same work fixed the native
`SYS_OPEN`/`SYS_UNAME` argument-register bug that made `open(2)` return
`EINVAL`.

The memory numbers swing by an order of magnitude because the benchmark uses
freshly mapped pages: the first pass faults in and zeroes them, later passes
run from cache. Treat the range as honest and the median as the fair summary.
Methodology, cycle accounting and what each number includes:
[docs/PERFORMANCE.md](docs/PERFORMANCE.md).

## Limitations

These are real and verified against the code; do not assume otherwise.

* **SMP M1, not general SMP.** The BSP brings up up to four APs from the
  ACPI MADT with INIT-SIPI-SIPI, each with per-CPU GDT/TSS, LAPIC timer and
  idle task; kernel threads run on the global queue and TLB shootdown/IPIs
  are tested under `-smp 4`. Native/Linux ring-3 tasks and the shell remain
  BSP-pinned while VFS/drivers are not generally SMP-safe. There is no x2APIC
  register mode, NUMA, CPU hotplug, load balancing/parking pool or
  Linux-task SMP, and no physical-hardware AP-boot claim. `make test-smp`.
* **Persistence is one 384 MiB FerrumFS2 partition by default.** The Rust
  ATA bus-master DMA driver (PIO fallback) reads the type-0x99 MBR partition and auto-mounts it at
  `/disk`. FerrumFS2 uses 4 KiB blocks, `u64` file sizes and extents; the VFS
  no longer imposes a 256 MiB per-file cap, so a file is bounded by free space
  and the bounded writer metadata caps. `make test-largefile` writes and
  verifies a 300 MiB file plus a snapshot. `build/ffs2.img` is the
  deterministic 384 MiB host-generated FFS2 image used by `hostfs` and the
  tests. The VFS holds 1024 nodes. FFS2 has no journal; crash safety is COW
  metadata plus the superblock ring.
  The initrd remains read-only; `/tmp` is still in memory.
  The next-generation design is [docs/FERRUMFS2_DESIGN.md](docs/FERRUMFS2_DESIGN.md):
  checksummed COW metadata, extents, inline files, snapshots/reflink,
  permissions and TRIM. The kernel mounts host-generated FFS2 images through
  the A14 block/mount layer (ATA/AHCI/NVMe), read-only or read-write. The M1
  write path does COW metadata commits, data writes at arbitrary offsets,
  truncate, create, mkdir, rename, unlink, rmdir, symlinks (inline or
  extent-backed) and hard links with `nlink`; persistent snapshots can be
  created/listed/deleted and mounted read-only with generation pinning.
  mmap, rollback/writable snapshots and kernel fsck/repair are still absent.
  Link semantics and test coverage are in
  [docs/LINKS.md](docs/LINKS.md); see also
  [docs/FFS2_KERNEL.md](docs/FFS2_KERNEL.md).
* **Native shell is real but not complete.** A freestanding `/bin/sh` runs
  pipelines, redirections, functions and external native/Linux programs, and
  native PTY job control (`jobs`/`fg`/`bg`/`kill %n`, Ctrl-Z) works. Line
  editing/arrow history, persistent history, arrays/`[[`, process substitution
  and traps remain; the API plan is
  [docs/PROCESS_FILE_API.md](docs/PROCESS_FILE_API.md).
* **Networking has SLAAC/NDP and external IPv6 TCP.** The e1000 driver is
  polled (no PCI IRQ). DHCP and NTP work; the default user-net address is
  10.0.2.15/24 with gateway 10.0.2.2 and DNS 10.0.2.3. IPv6 has EUI-64
  link-local, RS/RA SLAAC, DAD, a bounded NDP cache and external TCP over
  QEMU user-net. There is no DHCPv6/RDNSS, fragmentation/reassembly, MLD,
  IPv4-mapped dual-stack, VLAN, netlink configuration or TCP congestion
  control; DNS is A-record only. Without an
  e1000 the boot log and shell commands say networking is disabled instead of
  failing.
* **USB supports root ports and USB 2.0 hubs.** xHCI HID and BOT mass
  storage work directly and behind hubs, with polled hotplug and mounted-
  storage EBUSY/offline handling. SuperSpeed hubs, multi-TT operation, UAS
  and multiple LUNs are not implemented. A laptop whose touchpad is I²C/HID
  over I²C still has no pointing device.
* **64 GiB physical ceiling.** The PMM manages usable RAM up to 64 GiB with a
  dynamically placed bitmap (12 GiB tested); the kernel identity map uses 2 MiB
  pages below 8 GiB and 1 GiB pages above. Physical 4–16 MiB stays reserved for
  Linux low images. Linux task PML4s now map 1..64 GiB supervisor.
* **64 MiB user address window.** Each process gets `USER_BASE=1 TiB` plus
  64 MiB: image at +4 MiB, 2 MiB stack ending at +30 MiB, `mmap` from +32 MiB
  to +56 MiB, and a 64 KiB stack ending at +16 MiB. A program cannot ask for
  more.
* **Native userland has no dynamic linker.** Only static `ET_EXEC` ELF64 is
  loaded for `/bin/*`; there is no `PT_INTERP`, no shared objects, no
  relocation processing beyond what the linker baked in. `user/validate.sh`
  enforces this for the shipped programs.
* **Linux ABI is broad but not Firefox-complete.** The in-tree loader runs
  static/dynamic/PIE glibc, `fork`/`execve`/`wait4`/signals, epoll LT/ET/
  one-shot, eventfd/timerfd/signalfd, pthreads, anonymous demand paging + COW,
  high mmap and strict seccomp. Real Firefox 160.0.1 starts and prints
  `--version` on BIOS+UEFI; the bounded file-backed page cache, classic-BPF
  seccomp and GTK3/GTK4 toolkit windows are now present.  Firefox headless
  still produces no PNG: `gfxtest` spawn returns EOPNOTSUPP, storage
  completion blocks and guest NSS-open is unproven.
* **Firefox/Zen.** The real Mozilla Firefox 160.0.1 `firefox-bin --version`
  exits 0 on BIOS and UEFI. Headless startup reaches profile/NSS/GTK/
  fontconfig/libxul/SpiderMonkey but produces no screenshot; the measured
  blockers are `gfxtest` spawn EOPNOTSUPP, storage completion and unproven
  guest NSS-open.  No page or window is claimed; Zen has not run. See
  [docs/FIREFOX.md](docs/FIREFOX.md), [docs/LINUX_ABI.md](docs/LINUX_ABI.md)
  and [compat/docs/FIREFOX_FEASIBILITY.md](compat/docs/FIREFOX_FEASIBILITY.md).
* **Static image address.** User programs are linked at `USER_BASE + 4 MiB`
  and must have their first `PT_LOAD` there.
* **No KPTI.** Kernel and user share the page tables (user pages are
  `U/S=1`, kernel pages `U/S=0`), so Meltdown-style attacks are not mitigated.
  SMEP/SMAP/NX are enabled, and user copies go through explicit page-table
  walks with range and permission checks.
* **Native ABI vDSO v2.** Ring-3 monotonic/realtime clocks, uid/gid, plus
  native `clock_gettime`/`readv`/`writev` with measured results in
  `docs/NATIVE_API_PERF.md` (TCG numbers only).
* **GPU M1.** virtio-gpu feature/capset probing, a bounded GEM allocator,
  KMS scanout and one verified virgl 3D clear path (`make test-gpu`). The render node,
  PRIME and software syncobj exist; there is no GBM/EGL/GLES/Vulkan API yet.
  Vulkan V0 is verified: the real Khronos loader enumerates the lavapipe CPU
  device through the Linux ABI (`make test-vulkan`), with no GPU, WSI or Venus
  claim ([docs/VULKAN.md](docs/VULKAN.md)).
* **Wayland subcompositors and clipboard.** `wl_subcompositor`/`wl_subsurface`
  stacks, desync and destroy, plus real `wl_data_device` clipboard/DnD
  payloads (`make test-wayland`).
* **GTK3/GTK4 toolkit windows.** Real GTK windows render on BIOS and UEFI
  through the shipped Wayland compositor (`make test-gtk`); this is a toolkit
  proof, not Firefox/WebKit or X11 parity.
* **Default desktop theme `ferrum-nocturne`.** Floating top bar, dock,
  launcher, workspaces, live system monitor and a keybind cheatsheet in the
  native Wayland desktop (`make test-desktop`).
* **Multi-client audio mixer.** `/dev/audio` accepts up to 8 mixed clients
  with 44.1 kHz resampling, per-client/master gain and mute, and
  `/dev/audioctl` stats (`make test-audio`). Not ALSA/Pulse/PipeWire.
* **USB 3 SuperSpeed.** xHCI root ports negotiate 5 Gb/s, parse BOS/SS
  descriptors and run SuperSpeed BOT storage; `make test-usb3`. USB3 hubs and
  SuperSpeed HID are untested because QEMU 8.2 has no such models.
* **virtio 1.0 block and network.** `vdN` disks and virtio-net are modern
  virtio PCI devices with split rings; `make test-virtio` covers 512/4Kn and
  BIOS/UEFI (see `docs/VIRTIO.md`).
* **Linux ABI gap coverage.** rseq, epoll_pwait2, faccessat2, fchmodat2 and
  the sched_* family are live; `tests/linux/syscall-matrix.tsv` tracks all 379
  numbers. This is still not a complete Linux ABI (see `docs/LINUX_ABI.md`).
* **Read-only `/proc` M1.** Live `meminfo`/`cpuinfo`/`stat`/`uptime`/
  `loadavg`/`mounts` plus per-pid `status`/`stat`/`statm`/`maps`/`limits`
  and `self/fd` links are synthesized per open; see `docs/PROCFS.md`.
* **Bounded ASLR M1; no KPTI or swap.** Linux exec randomizes the stack,
  high-mmap cursor, PIE/ET_DYN load bias and ld.so base within the existing
  low-window/high-arena invariants; `ADDR_NO_RANDOMIZE` restores deterministic
  layouts (see `docs/ASLR.md`). Native mappings are eager; Linux anonymous
  private mappings are demand-paged, `fork` is copy-on-write and mounted-file
  maps use a bounded 32 MiB page cache (see `docs/DEMAND_PAGING.md`,
  `docs/PAGE_CACHE.md`). There is no KPTI, swap or reclaim-to-disk, and the
  ELF loader is still eager.
* **Secure Boot must be off.** The images are unsigned.
* **The native desktop is an M1, not GNOME/KDE.** The legacy `gui` and the
  native Wayland shell move, focus, raise, resize, maximize and close windows;
  the native shell has no UEFI gate yet. Clipboard/data-device, drag-and-drop,
  IME, accessibility, layer-shell/xdg-decoration, subsurfaces/popups, toolkit
  clients, X11/XWayland and GPU/EGL are absent. Native text uses Spleen 8x16
  CP437 (no CJK/shaping); GTK/Firefox use the staged DejaVu/Noto/Droid system
  collection with a CJK fallback.
* **BIOS path falls back to VGA text** if VBE mode setting fails; screenshots
  still work but colours and font come from the VGA text mode.
* **No real hardware testing claims beyond the BIOS/UEFI boot paths.** See
  [docs/HARDWARE.md](docs/HARDWARE.md) for what has and has not been tried.

## License and third-party notices

Project text, build tooling and the UEFI loader are MIT-licensed; see
[LICENSE](LICENSE).

**Fonts are permissively licensed.** `kernel/src/font.rs` is generated from
Spleen 8x16 IBM CP437 (BSD-2-Clause). The scalable system collection under
`system/fonts/` uses DejaVu, Noto and Droid Sans Fallback under their own
permissive notices, copied into `system/fonts/licenses/`. None of the fonts
imposes GPL on the kernel or `/bin/desktop`; the old GPL `default8x16` table
is gone.

The UEFI loader (`boot/uefi/`) contains no third-party code: the protocol
definitions in `efi.h` were written for this project from the UEFI
specification. No EDK2, no gnu-efi, no libc.

Docs index:

| Document | Contents |
|----------|----------|
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | boot flow, memory, scheduler, syscalls, VFS, invariants |
| [docs/PERFORMANCE.md](docs/PERFORMANCE.md) | how the numbers were taken, what they mean |
| [docs/BUILDING.md](docs/BUILDING.md) | prerequisites, exact commands, troubleshooting |
| [docs/HARDWARE.md](docs/HARDWARE.md) | USB install, firmware setup, laptop caveats |
| [docs/BOOT_ABI.md](docs/BOOT_ABI.md) | BootInfo and loader contract |
| [docs/SYSCALL_ABI.md](docs/SYSCALL_ABI.md) | native system call numbers and structures |
| [docs/LINUX_ABI.md](docs/LINUX_ABI.md) | native Linux ELF support, evidence and Firefox/Zen blockers |
| [docs/INITRD_FORMAT.md](docs/INITRD_FORMAT.md) | initrd archive layout |
| [tests/README.md](tests/README.md) | harness behaviour and options |
| [boot/uefi/README.md](boot/uefi/README.md) | UEFI loader internals and quirks |

* **Service supervisor.** `svcd`/`svc` supervise up to 8 native or Linux
  services with respawn, logs and an AF_UNIX control socket
  (`make test-svcd`). It is not systemd or PID 1.
