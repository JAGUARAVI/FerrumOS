<p align="center">
  <img src="docs/media/hero.svg" alt="FerrumOS — a from-scratch x86_64 operating system in Rust" width="100%">
</p>

<p align="center">
  <a href="https://github.com/JAGUARAVI/FerrumOS/releases/tag/v0.1.4"><img alt="release" src="https://img.shields.io/github/v/release/JAGUARAVI/FerrumOS?include_prereleases&label=release&color=4f7cff"></a>
  <img alt="platform" src="https://img.shields.io/badge/platform-x86__64%20BIOS%20%2B%20UEFI-4f7cff">
  <img alt="kernel" src="https://img.shields.io/badge/kernel-monolithic%20Rust-4f7cff">
  <img alt="license" src="https://img.shields.io/badge/license-MIT-2da44e">
  <a href="docs/MEDIA.md"><img alt="evidence" src="https://img.shields.io/badge/evidence-media%20%2B%20logs-8a5cf6"></a>
</p>

<h3 align="center">Own loaders. Own kernel. Own ABI. Own filesystem. Own desktop. Own browser. Real Linux binaries too.</h3>

FerrumOS is a monolithic x86_64 operating system written from scratch in Rust.
It has its own BIOS and UEFI loaders, kernel, native system-call ABI, virtual
filesystem, FerrumFS2 filesystem, network stack, drivers, display manager,
Wayland compositor, desktop, browser and userland. A separate Linux x86_64 ABI
layer runs unmodified Linux ELFs, including glibc, pthreads, GTK, Xwayland,
GNOME Shell and the real Mozilla Firefox 160.0.1 binary.

It is **not** a Linux distribution: there is no Linux kernel, GRUB, gnu-efi,
libc in the kernel or third-party kernel crate. QEMU is the test machine; real
x86_64 hardware is the target. This alpha makes no physical-hardware claim
beyond the validated firmware paths.

> **The 0.1.4 rule:** where a claim can be tested, it names the gate, log,
> QMP capture or raw measurement behind it. Where it cannot, the limitation
> is stated. The method is described in [Claims and evidence](#claims-and-evidence) and [Is this a LARP?](#is-this-a-larp).

---

## Why FerrumOS?

Most "from scratch" OS projects stop at a serial shell. FerrumOS is trying to be
a general-purpose system you could actually live in, while keeping the
from-scratch path honest:

- **Two real ABIs, one kernel.** Native code uses `syscall` ABI v2 (with the
  legacy `int 0x80` entry preserved). Linux binaries use `syscall`/`sysret`,
  a private PML4 and an in-tree `ld.so`. Both are gated, and neither is a
  userspace emulator.
- **A filesystem with COW metadata, snapshots and a crash matrix.** FerrumFS2
  is the persistent `/disk` format. `fsck.ffs2`, host-side readers/writers and
  a power-cut test matrix live in the tree.
- **A real graphical stack.** Native toolkit, compositor, display manager,
  Settings app and a browser with its own DOM/CSS/Boa engine. Not a framebuffer
  demo with one rectangle.
- **Real Linux software, not reimplementations.** Firefox 160.0.1, GTK3/GTK4,
  Xwayland and GNOME Shell 46 execute as Linux binaries through the Linux ABI.
- **The native ABI is measured against Linux on the same workload.** The
  benchmarks and their raw result directories are in the repo. Where Linux
  wins, the README says so.
- **The evidence is part of the product.** Every media file has a provenance
  entry in [docs/MEDIA.md](docs/MEDIA.md); every performance chart names its
  CSV row and source directory.

---

## Gallery

| | |
|---|---|
| ![FerrumOS 0.1.4 full image SDDM greeter](docs/media/full-image-greeter.png) | ![FerrumOS 0.1.4 full image Nocturne desktop](docs/media/full-image-desktop.png) |
| **Full image greeter (0.1.4).** `ferrum-0.1.4-full.img.xz` boots straight into the packaged SDDM Breeze greeter with the `ferrum` account and all 8 installed sessions selectable. Captured by the full-image smoke run. | **Nocturne desktop from the full image.** Typed PAM login as `ferrum` through SDDM -> kernel/logind session -> native desktop. The same image also installs Hyprland, Sway, GNOME Shell 46, Plasma 5.27, end-4/QuickShell, X11/Xwayland and Firefox. |
| ![Firefox on FerrumOS](docs/media/firefox-network-window.png) | ![External HTTPS in the native browser](docs/media/browser-https-example-com.png) |
| **Real Firefox 160.0.1.** The Mozilla binary in a Wayland `xdg_toplevel`, loading the HTTP→HTTPS redirect fixture from `make test-firefox-window-net`. This is a loopback fixture, not YouTube. | **Real external HTTPS.** The in-tree browser loading `https://example.com/` through the network stack, rustls and HTTP/2. Captured by `make test-browser-external`. |
| ![GNOME Shell 46 on FerrumOS](docs/media/gnome-shell-46.png) | ![Wikipedia in the native browser](docs/media/browser-https-wikipedia.png) |
| **GNOME Shell 46 / Mutter 46.2**, nested on the FerrumOS `wl_shm` compositor through Xwayland. QMP-evidenced pixels; a partial nested-session milestone, not a GNOME desktop product. | **A real article over HTTPS.** `https://en.wikipedia.org/wiki/Ferrum` in the in-tree browser. Layout is a bounded subset; the bytes and title are real. |
| ![Sway and GTK session](docs/media/sway-gtk-session.png) | ![X11 session](docs/media/x11-session.png) |
| **Sway 1.9 + GTK3 session** launched through the SDDM-class chooser. The checkerboard is the parent compositor background; this is a real session proof, not a configured Sway desktop with a bar and dotfiles. | **X11/Xwayland session** launched from the greeter. A real X11 client and teardown; not an Xorg desktop or full portal stack. |
| ![Hyprland on FerrumOS](docs/media/hyprland-session.png) | |
| **Hyprland 0.42 + Aquamarine 0.2.** Installed as a real `.fpkg` and launched by the display manager through PAM/logind; nested on the `wl_shm` compositor with Mesa softpipe. A real session, not GBM/DRM parity. | |
| ![Native tiling compositor](docs/media/tiling-browser.png) | ![FerrumOS system status](docs/media/system-status.png) |
| **Native tiling compositor.** `--tiling` master/stack layout with gaps, borders and a real browser tile. This is our tiling M1, not Hyprland. | **`/bin/status`.** One live report for identity, memory/storage pressure, network/DHCP, sessions and privilege, busiest tasks and recent audit events, with ANSI colour, a neofetch-style `--fetch` layout and `--json`/`--short`/`--check`. |

More captures, including the Firefox local-page proof and the raw QMP frames
behind the GNOME and Firefox gates, are linked from
[docs/MEDIA.md](docs/MEDIA.md).

---

## Feature matrix

Status vocabulary: **Implemented** (code + a named gate), **Bounded** (works
within explicit limits), **Partial** (some paths work), **Not implemented**.
The owning document has the detailed boundary; this table is a map, not the
contract.

| Area | What runs | Status | Evidence |
|---|---|---|---|
| Boot | BIOS MBR + stage2 and UEFI `BOOTX64.EFI`; same 128-byte handoff; kernel at physical 16 MiB with a 64 MiB image+stack bound | **Implemented** | `make test`, `make verify`, [ARCHITECTURE.md](docs/ARCHITECTURE.md) |
| Kernel | Monolithic Rust, SMP BSP + up to 4 APs, buddy PMM (orders 0–24, 64 GiB ceiling), slab heap, preemptive scheduler, ACPI/LAPIC/PIT | **Bounded** | `make test-smp`, `make test-pmm`, [MEMORY.md](docs/MEMORY.md), [SMP.md](docs/SMP.md) |
| Native ABI | `syscall` v2 and legacy `int 0x80`; numbers 0–109; vDSO clock/identity page; batched readv/writev; registered poll sets | **Implemented** | `make test-nativeabi`, `make test-abi-perf`, [SYSCALL_ABI.md](docs/SYSCALL_ABI.md) |
| Linux ABI | static/dynamic/PIE glibc through an in-tree `ld.so`; pthreads/futex/TLS; fork/exec/wait4; signals; COW; page cache; `/proc` and `/sys`; seccomp; epoll; PTY job control; bounded ASLR; real `openat2`/`mseal`/`membarrier`/`fsopen`/`fsmount`, fanotify notification class, kexec handover, sysfs(2)/lookup_dcookie(2), loadable ET_REL modules (368 live, 18 ENOSYS) | **Bounded** | `make test-linux`, `make test-threads`, `make test-aslr`, `make test-procsys`, [LINUX_ABI.md](docs/LINUX_ABI.md) |
| Storage | FerrumFS2 COW metadata, snapshots, xattrs/ACLs, crash matrix, >256 MiB files; FAT32; NTFS read-only; exFAT read/write; ext2/3/4 read-only; MBR/GPT; 512 B and 4Kn | **Implemented / Bounded** | `make test-fs`, `make test-ffs2`, `make test-largefile`, `make test-4kn`, [FILESYSTEM.md](docs/FILESYSTEM.md) |
| Networking | e1000/e1000e, virtio-net, RTL8139; ARP, IPv4/IPv6, ICMP, UDP, DNS, DHCP, NTP, TCP client/server; two NICs; software 802.1Q VLANs; native and Linux sockets | **Bounded** | `make test-net`, `make test-ipv6`, `make test-net-vlan`, [NETWORKING.md](docs/NETWORKING.md) |
| USB / input | xHCI boot HID keyboard/mouse/tablet, USB 2.0 hubs, USB 3.x ports, BOT/SCSI storage, hotplug; PS/2 and virtio-tablet | **Bounded** | `make test-usb`, `make test-usb-hub`, `make test-usb-storage`, [DRIVERS.md](docs/DRIVERS.md) |
| Graphics / audio | Framebuffer console, virtio-gpu KMS/dumb buffers/GEM/PRIME, DRM render node, Mesa softpipe EGL/GLES2, virgl 3D UAPI/submit path, Intel HDA playback + sink-monitor capture, ALSA UAPI, native PulseAudio server/monitor | **Bounded** | `make test-drm`, `make test-egl`, `make test-virgl`, `make test-audio`, `make test-audio-alsa`, `make test-pulse`, [DRIVERS.md](docs/DRIVERS.md) |
| Desktop | Native Nocturne toolkit/shell, Settings app, `wl_shm`/xdg-shell compositor, clipboard, D-Bus/logind, opt-in tiling M1 | **Implemented / Bounded** | `make test-desktop`, `make test-settings-gui`, `make test-wayland-tiling`, [DESKTOP.md](docs/DESKTOP.md) |
| Display manager | Typed greeter → PAM (`pam_unix`, Argon2id shadow) → kernel session + logind → installed session → logout; installable Hyprland `.fpkg` | **Implemented** | `make test-dm`, `make test-dm-hyprland`, `make test-pam`, `make test-pam-session`, [SECURITY.md](docs/SECURITY.md), [DESKTOP.md](docs/DESKTOP.md) |
| GNOME / Sway / GTK | Real GNOME Shell 46 nested on the native compositor; Sway/GTK session package; GTK3/GTK4 windows; Xwayland rootless; opt-in X11 session from the greeter | **Partial** | `make test-gnome`, `make test-de`, `make test-x11`, `make test-dm-x11`, [DESKTOP.md](docs/DESKTOP.md) |
| Hyprland | Real Hyprland 0.42.0 + Aquamarine 0.2.0 through the Linux ABI, nested on the native `wl_shm` compositor with Mesa softpipe EGL/GLES2; installed as a `ferrum-hyprland` `.fpkg` and launched by the DM (PAM/logind) | **Bounded M1** | `make test-dm-hyprland`, [DESKTOP.md](docs/DESKTOP.md) |
| Browser | Native-ABI browser with forgiving HTML, DOM arena, CSS, Boa 0.21.1 JavaScript, PNG, rustls TLS and HTTP/2 | **Bounded** | `make test-browser`, `make test-browser-external`, [BROWSER.md](docs/BROWSER.md) |
| Firefox | Real Firefox 160.0.1 through the Linux ABI: about:blank toplevel, local-page pixels, network-window gate (HTTP, redirect, HTTPS, bad cert) | **Partial** | `make test-firefox-window`, `make test-firefox-window-net`, [COMPAT.md](docs/COMPAT.md) |
| Shell / userland | Native `sh` with pipelines, redirection, functions, job control and a line editor; coreutils-style tools; `edit` TUI; dash/BusyBox/bash/zsh through the Linux ABI | **Implemented** | `make test-shell`, `make test-shelljobs`, `make test-userland`, [SHELL.md](docs/SHELL.md) |
| Live facts / LARP | `/bin/larp`: deterministic live `SYS_UNAME`/`SYS_INFO`/`SYS_MOUNTS`/`SYS_SESSION` report with `--json` and `fabricated_metrics: 0` | **Implemented** | `make test-larp`, [USERLAND.md](docs/USERLAND.md) |
| System status | `/bin/status`: live identity, uptime, memory/storage pressure, network/DHCP, sessions/privilege, runnable/zombie tasks, busiest tasks and credential/session audit events; ANSI plus `--fetch`/`--short`/`--json`/`--check` | **Implemented** | `make test-status`, [USERLAND.md](docs/USERLAND.md) |
| Terminal TUIs | `/bin/htop` live process/resource view and `/bin/flex` animated neon dashboard; real PTY input, `q` exit and termios restore; an opt-in OpenTUI Rust-binding flex proof (Linux ABI, external Zig archive) evaluated without replacing native flex | **Implemented / Bounded** | `make test-tui`, `make test-flex-opentui` (external archive), [USERLAND.md](docs/USERLAND.md) |
| Packages / services | `.fpkg` v1 local packages, repository index, transactions and rollback; `svcd`/`svc`; native D-Bus broker + logind; display manager | **Bounded** | `make test-pkg`, `make test-pkg-repo`, `make test-dbus-full`, [PACKAGING.md](docs/PACKAGING.md) |
| Toolchain | Native C/C++/Rust SDK; in-guest TinyCC; Clang/LLVM 18, GNU binutils, GCC 13.3.0 PIE front ends, Python 3.12, Node 18, rustc 1.100; musl + libc++ runtime | **Implemented / Bounded** | `make test-sdk-full`, `make test-toolchain`, [TOOLCHAIN.md](docs/TOOLCHAIN.md) |
| Security | DAC + ACLs, capabilities, Argon2id shadow, PAM ABI, seccomp, W^X, SMEP/SMAP, ABI gates, Linux ASLR M1 | **Bounded** | `make test-security`, `make test-auth`, [SECURITY.md](docs/SECURITY.md) |
| Performance | Measured native vs Linux ABI, vDSO, batching, pipes, FFS2; raw results and charts in-tree | **Measured (TCG)** | [PERFORMANCE.md](docs/PERFORMANCE.md), [charts](docs/media/perf/) |

---

## Architecture

![FerrumOS architecture](docs/media/architecture.svg)

The boot path is deliberately small and deterministic:

```text
BIOS MBR + stage2 ─┐
                   ├─ 128-byte boot info ─► kernel at 16 MiB ─► vmm ─► pmm ─► heap
UEFI BOOTX64.EFI ──┘                                            │
                                                                ├─ GDT/IDT/TSS, Linux ABI init
                                                                ├─ drivers + VFS + network
                                                                └─ scheduler ─► native or Linux user task
```

The kernel is linked non-relocatably at physical `0x01000000` (16 MiB); the
Linux low user window is `4..16 MiB`. Both loaders jump to the same entry and
pass the same handoff. The linker asserts the 16 MiB base and a 64 MiB
image+stack bound. `make verify` checks the stage2 header, kernel non-overlap,
the FAT32 ESP and the FFS2 partition extents on both images.

The kernel image was reduced from 13,268,224 to 10,047,168 bytes
(**-3,221,056 bytes, -24.28%**) on main `40945029` by moving the inotify
instance table, the epoll table and the diagnostic IPC ring from `.data` to
`.bss` (`.data` 6,665,472 -> 3,452,608 bytes). The 0.1.3 image measured
**10,104,512 bytes** with the LARP/status/FLEX/htop userland in the embedded
initrd, 3,163,712 bytes (**-23.84%**) below the pre-`.bss`
image. The PMM excludes the linked kernel range and the loader's
full 16–80 MiB reservation, then places metadata above it. The Rust research
report and its host prototypes are in [REPORT.md](REPORT.md); its stack-budget
and ownership/wait-queue items are recommendations, not implemented fixes.

See [ARCHITECTURE.md](docs/ARCHITECTURE.md) for the init order, page-table
layout, syscall entry and subsystem map.

---

## Quick start

### Requirements

- Linux host with `rustc`/`cargo` (stable), the `x86_64-unknown-none` Rust
  target, host `gcc`/`ld`/`objcopy` with 32-bit assembly support, `clang`,
  `lld-link`, `llvm-objcopy`, `qemu-system-x86_64`, `mtools`,
  `dosfstools` (`/usr/sbin` on `PATH`) and Python 3.9+.
- UEFI runs need OVMF 4 MiB at `/usr/share/edk2/x64/OVMF_{CODE,VARS}.4m.fd`.
- Linux-ABI gates additionally need host `gcc` with static and dynamic libc.

### Build and boot

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

git clone https://github.com/JAGUARAVI/FerrumOS.git
cd FerrumOS
make -j4                 # userland → initrd → kernel → loaders → BIOS + UEFI images
make run                 # BIOS image in QEMU (KVM when available, TCG otherwise)
make run-uefi            # UEFI image in QEMU with OVMF
```

The images are `build/ferrum-bios.img` and `build/ferrum-uefi.img`: 512 MiB
sparse hybrids with a 64 MiB FAT32 ESP and a 384 MiB FerrumFS2 `/disk`
partition. The BIOS and UEFI images are byte-identical by design — the same
deterministic image builder produces both firmware paths.

### First boot

The serial console starts as an unauthenticated root shell on the test image.
That is intentional for recovery, and it is also why this is a test release.
Useful first commands:

```text
ferrum:/# uname
ferrum:/# larp
ferrum:/# status
ferrum:/# ls /disk
ferrum:/# run /bin/browser about:ferrum
ferrum:/# run /bin/browser https://example.com/
ferrum:/# dm
```

`dm` starts the graphical display manager. The shipped test account is
`ferrum` with password `ferrum`; it is a test credential, not a security
model. Change it before exposing an image to anything.

### SDK and in-guest compilers

```sh
make sdk                 # native C/C++/Rust SDK sysroot + samples
make test-sdk            # host ELF/ABI/guard checks
make test-sdk-cc         # compile and run C inside the guest with TinyCC
make test-toolchain      # Clang/LLVM, Python, Node, Rust, GNU binutils in-guest
```

See [TOOLCHAIN.md](docs/TOOLCHAIN.md) for the native target at
`0x10000400000`, the SDK linker scripts, the musl/libc++ runtime and the exact
limitations (the GCC 13.3 PIE front ends are present but the full toolchain KVM gate is pending; no `dlopen` in the musl runtime).

---

## A short tour

```text
ferrum:/# status
  FERRUMOS STATUS  v0.1.4
  ------------------------------------------------------------
[ok]   identity   FerrumOS 0.1.4 x86_64  |  native ABI v2  |  1 CPU
[ok]   uptime     00:00:02 (2 s)  |  4 tasks  |  3 runnable
[ok]   memory     1023 MiB total  |  929 MiB free  |  9% used
[ok]   storage    /disk 369 MiB free of 384 MiB (96% free)
[ok]   mounts     / memfs rw | /dev devtmpfs rw | /disk ferrumfs2 rw 369/384 MiB | /esp fat32 ro 50/62 MiB
[ok]   network    up  |  10.0.2.15/24  |  gw 10.0.2.2  |  dhcp 86400 s  |  rx 4 tx 6
[note] session    none (serial recovery console)
[note] privilege  uid=0 euid=0 gid=0 egid=0 groups=0  |  root
[ok]   processes  4 total  |  0 zombies  |  busiest: idle0(229 ticks), ksh(48 ticks), netd(22 ticks)
[ok]   activity   1 event buffered  |  recent: cred-attach(pid 3 uid 0)
[ok]   health     all checks passed  |  2 notes
```

This is an unedited BIOS capture from `make test-status` on 2026-11-29;
live values vary. `status` is a diagnostic, not a benchmark: every value is
read at run time through a native syscall, and `--json` emits one canonical
line for scripts and the `make test-status` gate. ANSI colour is on by
default; `--no-color` is the serial-test form.

Run `/bin/status` in the guest for the live values. `--fetch` prints the
same readings in a neofetch-style logo layout, `--short` prints one line,
`--json` emits one canonical line for scripts, and `--check` exits non-zero
when a warning or a failed read is present.

### htop and flex

`/bin/htop` is a native process/resource view: memory and `/disk` bars,
runnable/zombie counts, and a sortable task table whose CPU% is the observed
share of scheduler ticks between samples. `/bin/flex` is the animated FLEX
dashboard: a neon FERRUMOS block wordmark, scanline/glitch frames, a
load-derived signal waveform plus live memory, disk, network, task, session,
audit and health panels. Both use the alternate screen and raw termios, and
both restore the terminal on `q`/Ctrl-C. They need a real terminal (desktop
terminal or PTY); the serial recovery console is not a termios terminal. The
gate is `make test-tui`, which drives both through native PTYs on BIOS and
UEFI and checks the first frame, keys and exact termios restore.

![FerrumOS FLEX animated dashboard](docs/media/flex-dashboard.png)

```text
ferrum:/# ls /disk
ferrum:/# ffs2snap list /disk
ferrum:/# net
ferrum:/# pkg search
ferrum:/# mount
ferrum:/# ps
ferrum:/# run /bin/browser about:ferrum
ferrum:/# linux /disk/bin/qjs -e 'print(1+1)'
```

The native shell tokenizes quotes and supports pipelines, redirection,
functions and interactive job control. Real dash, BusyBox `sh`, bash and zsh
also run through the Linux ABI. See [SHELL.md](docs/SHELL.md).

---

## Desktop environments

FerrumOS does not pretend that one compositor is every desktop. The current
stack has different, separately gated layers:

### Ferrum Nocturne (native, default)

The in-tree desktop is a native Rust toolkit and shell on the bounded
`wl_shm`/xdg-shell compositor. It provides a wallpaper, top panel with live
clock and status, launcher, five client-side workspaces, a dock, live
terminal/clock/about/system-monitor windows, drag/focus/raise, configure-snap
resize, maximize, a keybind cheatsheet, clipboard notes and a four-pane
Settings app (System/Network/Appearance/About).

The optional `--tiling` mode adds master/stack tiling, gaps, borders, four
server-side workspaces and keyboard bindings. It is a **tiling M1**, not
Hyprland or Sway parity: one output, CPU composition, no animations, no
layer-shell.

<p align="center">
  <img src="docs/media/settings-system.png" alt="FerrumOS Settings — System pane, release 0.1.3" width="100%">
</p>

*The four-pane Settings app on 0.1.3 (image capture from that release): live hostname, release, uptime, native ABI
and DHCP state. Its About pane states the real boundary: the serial console and
this desktop run as uid 0, and there is no authentication or daemon separation
behind the store.*

Gates: `make test-desktop`, `make test-settings-gui`, `make test-wayland`,
`make test-wayland-native`, `make test-wayland-tiling`.

### Display manager (real login)

`dm` starts a typed greeter on the compositor. It authenticates through the
native `libpam.so.0` ABI and `pam_unix` against the Argon2id shadow database,
creates a kernel session and a logind record, transitions credentials, starts
the selected session, and returns to a fresh greeter on logout.

<p align="center">
  <img src="docs/media/login-flow.gif" alt="FerrumOS greeter → desktop → greeter" width="100%">
</p>

*Three QMP frames from one `test-dm-sddm` run: greeter → authenticated desktop
→ logout → greeter. It is a frame sequence, not a video, and the desktop is
the native Nocturne shell.*

Gates: `make test-dm`, `make test-dm-sddm`, `make test-pam`, `make test-pam-session`, `make test-auth`.

### GNOME Shell 46 (nested, partial)

A real Ubuntu 24.04 GNOME Shell 46.0 / Mutter 46.2 / GJS 1.80.2 session runs
as a nested Wayland compositor on FerrumOS. Xwayland 24.1.6, an X11 WM and the
EGL preflight are real Linux binaries; QMP pixels show the GNOME top bar,
Activities, clock, notification and wallpaper. The full `gnome-session`
product (system bus, gsd, polkit, NetworkManager, GPU acceleration) is **not**
present, and the complete host gate has been blocked by host memory pressure.
See [the evidence](tests/desktop/evidence-gnome-2026-11-28/mapped/README.md).

### Sway / GTK session

The DE package lane installs a `ferrum-session` descriptor and a real
Sway/GTK3 session through `.fpkg` packages; `make test-de` proves install,
reboot persistence, session launch and QMP pointer/keyboard/pixel checks on
QEMU/KVM. It is a session proof, not a full Sway desktop with a configured bar
and dotfiles.

An opt-in `ferrum-x11.desktop` session starts the X11/Xwayland path from the
greeter. `make test-dm-x11` gates the session, teardown and QMP pixels, and
`make test-x11` covers the rootless Xwayland server, X11 WM and `xeyes`.
There is still no Xorg server or full desktop portal stack.

### Hyprland: installable nested session

`ferrum-hyprland` is a real `.fpkg`: Hyprland 0.42.0 + Aquamarine 0.2.0
(built with Xwayland/systemd disabled) runs as a Linux-ABI session nested on
the native `wl_shm` compositor. `make test-dm-hyprland` installs the package
and its runtime/GTK dependencies with the guest `pkg` manager into a fresh
FFS2 image, verifies the post-install generation, reboots, logs in through
PAM/logind, selects the installed descriptor, and proves Hyprland's
background and the GTK client's green/blue quadrants in QMP pixels; logout
returns to a painted greeter and Power off reaches logind. The gallery
capture is from that gate. The nested software-output session disables
variable frame rate (`misc:vfr=false`) so a mapped client is recomposited
into the FBO under TCG; this is a nested `wl_shm` workaround, not GPU/DRM
parity.

The nested output uses Mesa softpipe readback; there is no GBM/DRM/EGL
compositor path, linux-dmabuf, Xwayland inside Hyprland, layer-shell,
portals, IME/accessibility, multi-output or physical-hardware claim. The
native `--tiling` capture above is still the native compositor's own tiling,
not Hyprland.

### X11 and toolkits

Xwayland 24.1.6 runs rootless on the native compositor; `xeyes`, an X11 probe
and an X11 WM render. GTK3 and GTK4 hello windows run as real toolkit clients.
The display manager can launch the `ferrum-x11.desktop` session and tear it
down cleanly. There is no Xorg server, XWM, GLX/DRI3 or full desktop portal
stack. Gates: `make test-dm-x11`, `make test-x11`, `make test-gtk`,
`make test-wayland-clipboard`.

![X11 session through the display manager](docs/media/x11-session.png)

*An X11 colour client inside the opt-in X11 session, captured from the
`test-dm-x11` QMP scanout. The checkerboard is the parent compositor
background; this is a session proof, not an Xorg desktop.*

---

## Firefox and the web

### Real Firefox

`tests/firefox/` drives the **real Mozilla Firefox 160.0.1 Linux x86_64
binary** through the FerrumOS Linux ABI. It does not use a Linux VM. The
non-headless Wayland window opens a real `xdg_toplevel`; the about:blank stage
runs the Linux content sandbox at level 3 (`Seccomp: 2`, `NoNewPrivs: 1`), and
the local-page stage paints a three-colour fixture inside the toplevel.

The network-window gate (`make test-firefox-window-net`) adds a loopback HTTP
server and a test CA: HTTP 200, a 302 redirect to trusted HTTPS, a trusted
HTTPS 200, and a rejected-certificate error page with no plaintext request on
the bad listener. It records exact titles, QMP pixels, sandboxed e10s content
pids and a clean shell return.

**What is not claimed:** YouTube, general external-site rendering, e10s
content paint (the local-page stage is an explicit single-process fallback),
guest NSS SQL open, input/IME, GPU process or Zen. The Mozilla binary runs;
the browser is not a drop-in daily driver yet.

Evidence: [tests/firefox/README.md](tests/firefox/README.md),
[network-window PASS](tests/firefox/evidence-2026-11-28-net-reset/fix3/README.md),
[local window](tests/firefox/evidence-2026-11-28-main-window/).

### In-tree browser

`/bin/browser` is a static native-ABI ELF with no interpreter, no dynamic
libraries and no Linux syscall. It has a forgiving HTML parser, a DOM arena,
a CSS cascade with block/inline/bounded-flex layout, a PNG decoder and the
vendored no_std **Boa 0.21.1** JavaScript engine (lexical scopes, closures,
prototypes, classes, timers, events and synchronous external `<script src>`).

It speaks HTTPS through the vendored `no_std` rustls 0.23 / RustCrypto
provider with webpki-roots, SNI, chain/hostname/validity verification, ALPN
and HTTP/1.1 + HTTP/2/HPACK. `make test-browser-external` loads
`https://example.com/` and prints the exact URL, status, byte count, TLS
version, protocol, title and QMP pixel stats. It also loaded Google and
Wikipedia in the recorded run; layout parity is not claimed (Google renders
as an unstyled column and Wikipedia's Vector theme is flattened).

This is **not** Firefox, Zen, Gecko, Servo, WebKit, Blink or SpiderMonkey.
There is no asynchronous event loop, worker model, non-Latin font fallback or
SVG/JPEG/GIF/WebP image support in the in-tree engine.

Evidence: [BROWSER.md](docs/BROWSER.md),
[tests/browser/evidence-2026-11-27](tests/browser/evidence-2026-11-27/).

### YouTube has not been tested

The external HTTPS proof is example.com and Wikipedia; the Firefox network
proof is a loopback HTTP→HTTPS fixture. No YouTube capture or playback claim
is made for 0.1.4.

---

## Toolchain and runtimes

| Layer | What you can do | Gate |
|---|---|---|
| Native SDK | Compile static native C/C++/Rust programs at `0x10000400000` with `ferrum-cc`, `ferrum-c++`, `ferrum-rustc`; no libc in the kernel; syscall-backed libc subset; TLS linker script | `make sdk`, `make test-sdk`, `make test-sdk-guest` |
| TinyCC | Compile and run C **inside** FerrumOS at `/disk/bin/tcc` with a guest sysroot | `make test-sdk-cc` |
| musl + libc++ | ISO C11/POSIX subset, C++ exceptions/RTTI, pthreads, `std::thread`, `std::vector`/`string`/`map` on the native ABI | `make sdk-musl`, `make test-sdk-full-runtime` |
| Rust std | Second `os=linux, env=musl` target whose libc calls land in the musl port | `make test-sdk-rust-std` |
| In-guest LLVM | Clang/LLVM 18.1.3, lld, GNU binutils 2.42, Python 3.12, Node 18, rustc 1.100 volumes | `make test-toolchain` |
| Linux ABI compilers | Real glibc toolchain binaries run as Linux ELFs; `gcc` `cc1`/`cc1plus` are blocked by the 12 MiB Linux main-image window | `make test-toolchain` records the boundary |

Non-claims: no in-guest GCC C/C++ front end (Clang is the compiler; GNU
`as`/`ld` are staged), no `dlopen` in the musl runtime, no package-repo
integration for the full toolchain, no physical-hardware validation.
See [TOOLCHAIN.md](docs/TOOLCHAIN.md).

---

## Security

The implemented layer is a real classic-DAC model, not a sandbox marketing
story:

- per-task uid/euid/suid/fsuid, gid/egid/sgid/fsgid, supplementary groups and
  umask; VFS X/R/W checks with sticky directories and root execute-bit rules;
- FFS2 persists mode/uid/gid; FAT32 does not; memfs/initrd metadata is volatile;
- five per-thread Linux capability sets, `capget`/`capset`, xattrs and POSIX
  ACL storage/inheritance with ACL-aware VFS checks;
- native `Principal`/`ProcessCred`/`ThreadCred`/`Authority` side tables,
  sessions and a kernel audit ring (native 98–101);
- Linux `execve` applies setuid/setgid bits, suppresses them under
  `no_new_privs`/`nosuid`, publishes real `AT_UID/EUID/GID/EGID/AT_SECURE`, and
  supports KEEPCAPS/securebits/ambient;
- Argon2id shadow, a native `libpam.so.0` ABI with sixteen modules, and native
  setuid `su`/`passwd`; seccomp strict and classic-BPF filters; W^X user
  images; SMEP/SMAP; Linux ASLR M1 with `ADDR_NO_RANDOMIZE` fallback.

**Not present:** KPTI, native ASLR/KASLR, IOMMU, verified/secure boot, TPM,
keychain, LSM, user namespaces, tamper-proof audit or a security audit. The
serial console still starts as unauthenticated root on the test image. See
[SECURITY.md](docs/SECURITY.md).

---

## Performance

These are **measured QEMU TCG results**, not extrapolations. Guest TSC cycles
are the comparison unit within one boot; the host is shared and absolute
cycles vary. No physical-hardware, KVM, GPU, network-throughput or Firefox
render claim is made here.

![Native ABI v2 vs Linux ABI](docs/media/perf/perf-abi-entry.svg)

In the same boot, native ABI v2 measured fewer cycles than the Linux entry for
every matched call in the table: `getpid` 1.69x, `getppid` 1.99x and
`clock_gettime` 3.02x (Linux/native; boot B was 2.59x/4.48x/3.44x). The native
vDSO page is 57–449x cheaper than a Linux `getpid` syscall; a trapped native
clock call is still 7.9x cheaper than a vDSO read on the same run.

![FerrumFS2 write path](docs/media/perf/perf-ffs2.svg)

The FFS2 batched-COW commit cut one-byte writes 4.9x, 2 KiB writes 3.2x,
64 KiB Linux writes 1.9x and 64 KiB native writes 4.5x. The native ABI is
**not** uniformly faster: ATA-bound `/disk` reads measured 0.36–0.83x of Linux
in the small-N table, and open+close is mixed. The honest claim is the
measured set, not "native always wins."

More charts (vDSO, pipe wait queue, batching) and the raw CSV with source
citations are in [docs/media/perf/](docs/media/perf/). Reproduce with:

```sh
python3 tests/perf/run_bench.py --runs 5 --tag baseline
python3 tests/perf/compare.py tests/perf/results/base tests/perf/results/opt --label opt
python3 tools/perf_chart.py --check
```

See [PERFORMANCE.md](docs/PERFORMANCE.md) for the methodology, controls,
sampling rules and the saved result directories.

---

## Claims and evidence

An operating-system release is a set of falsifiable claims. We try to state
each claim with the smallest experiment that can fail, then publish the exact
command and the raw result. Screenshots are useful, but they are not evidence
of a syscall path, a filesystem invariant or a TLS handshake.

The evidence has four tiers:

1. **Source and build guards** — ELF shape, ABI tables, linker bounds,
   image-layout checks (`make verify`, `make test-browser-native-abi`).
2. **Serial gates** — boot, shell, VFS, drivers and Linux-ABI probes on both
   BIOS and UEFI (`make test`, `make test-linux`, `make test-fs`, ...).
3. **Pixel/input gates** — real QMP frames and injected keyboard/pointer
   events for the desktop, display manager, browser and Firefox
   (`make test-desktop`, `make test-dm`, `make test-browser`, ...).
4. **Measurements** — matched native-vs-Linux ABI, vDSO, batching, pipe and
   FFS2 benchmarks, with raw result directories and a chart generator
   (`docs/PERFORMANCE.md`, `docs/media/perf/`).

`/bin/status` is a convenience for bug reports, not a substitute for the
gates. It exists because the usual first ten minutes on Linux are spent
running `uptime`, `free`, `df`, `ip`, `ps`, `whoami` and `journalctl`
separately; one native command keeps those readings consistent. One call
prints identity and uptime, memory and storage pressure,
network/DHCP state and packet counters, the session and privilege, runnable
and zombie tasks with the busiest tasks, recent credential/session audit
events, and derived warnings. It reads `SYS_UNAME`, `SYS_INFO`, `SYS_CRED`,
`SYS_SESSION`, `SYS_MOUNTS`, `SYS_NETCTL`, `SYS_NETINFO`, `SYS_PS` and
`SYS_AUDIT` at run time; nothing is sampled from a host. `--short` is one
line, `--json` is canonical, and `--check` exits non-zero on warnings or a
failed read. The gate is `make test-status`: it boots both firmware paths,
checks the 0.1.4 version, ABI line, live sections and JSON schema, and fails
if the kernel and userspace disagree about the release.

### Known limits in this alpha

- Hyprland runs as an installable nested Aquamarine session with Mesa
  softpipe; it is not a GBM/DRM Hyprland desktop and has no layer-shell,
  portals or Xwayland inside the session.
- Audio capture is the post-mixer HDA sink monitor, not a microphone/ADC;
  there is no hardware capture, HDMI/DP, USB or Bluetooth audio.
- OpenTUI's TypeScript/React path needs Bun 1.3.14+ or Node.js 26.4+ with
  FFI; neither runtime exists here. The opt-in Rust-binding `flex-opentui`
  is Linux-ABI and needs an external Zig-built archive; native `/bin/flex`
  remains the default.
- Firefox has not rendered YouTube; the external HTTPS proof uses
  example.com and Wikipedia.
- The GNOME Shell 46 session is nested and partial; it is not a GNOME OS
  install.
- Performance figures are QEMU TCG measurements from this host. Physical
  hardware is the target, not a validated claim.
- Charts are generated from the committed CSV data; `perf_chart.py --check`
  fails if a chart drifts from it.

### The evidence contract

| Headline | Proof |
|---|---|
| Boots on BIOS and UEFI | `make test` (36-case serial suite per firmware), `make verify` (21 checks per image) |
| Native + Linux ABIs are real | `make test-nativeabi`, `make test-linux`, `make test-threads`, `make test-aslr` |
| FFS2 survives power cuts | `make test-ffs2-rw`, host `tests/ffs2/run.sh`, `ffs2snap` |
| Desktop and login work | `make test-desktop`, `make test-settings-gui`, `make test-dm`, committed QMP PNGs |
| GNOME runs | `make test-gnome`; [mapped-session evidence](tests/desktop/evidence-gnome-2026-11-28/mapped/README.md) |
| Firefox runs | `make test-firefox-window`, `make test-firefox-window-net`; [PASS log](tests/firefox/evidence-2026-11-28-net-reset/fix3/README.md) |
| External HTTPS works | `make test-browser-external`; [QMP frame](tests/browser/evidence-2026-11-27/browser-external-example-com.png) |
| Compilers run in-guest | `make test-sdk-full`, `make test-toolchain` |
| Performance numbers | [docs/PERFORMANCE.md](docs/PERFORMANCE.md), [raw CSV](docs/media/perf/perf-data.csv), `tests/perf/results/` |
| Media is real | [docs/MEDIA.md](docs/MEDIA.md) names the run and command for every image |

---

## Is this a LARP?

"LARP" is the internet's word for a project that performs competence with
screenshots instead of shipping behavior. Fair question. So we kept a command
for it: `/bin/larp` reads `SYS_UNAME`, `SYS_INFO`, `SYS_MOUNTS`,
`SYS_SESSION` and the task table, prints a deterministic report, and its
`--json` form carries `fabricated_metrics: 0`. The tone is cyberpunk; the
values are live kernel facts. It is a diagnostic, not a substitute for the
gates; `/bin/status` is the calmer triage companion added alongside it.

The gate is `make test-larp`: it boots BIOS and UEFI, checks the 0.1.4
version, native ABI line, mount list and JSON schema, and fails if the report
claims a release the kernel does not report. The capture below comes from that
BIOS gate.

![FerrumOS live LARP report](docs/media/larp-console.png)

---

## Releases

The current release is **v0.1.4**, the full desktop alpha. Start with
[the release notes](https://github.com/JAGUARAVI/FerrumOS/releases/tag/v0.1.4)
and verify the assets with `SHA256SUMS` before booting:

| Asset | What it is |
|---|---|
| `ferrum-0.1.4-full.img.xz` | **All-in-one desktop image**: SDDM autostart, native Nocturne desktop, Hyprland, Sway/GTK, GNOME Shell 46, Plasma 5.27, end-4/QuickShell, X11/Xwayland and real Firefox 160.0.1 (BIOS+UEFI hybrid, 2.1 GiB raw) |
| `ferrum-0.1.4-bios.img.xz` | Lean base hybrid image, BIOS boot (q35, TCG/KVM) |
| `ferrum-0.1.4-uefi.img.xz` | Lean base hybrid image, UEFI boot (OVMF) |
| `ferrum-0.1.4-packages.tar.xz` | Unsigned local `.fpkg` repository + index (DE/Plasma/GNOME/Hyprland/SDDM + Qt6/QuickShell/end-4 packages) |
| `ferrum-0.1.4-host-tools.tar.xz` | `hostfs`, `ffs2-read`, `ffs2-write`, `fsck.ffs2` |
| `ferrum-0.1.4-toolchain.tar.xz` | In-guest Clang/LLVM, Python, Node, rustc volumes |
| `ferrum-0.1.4-sdk.tar.xz` | Native C/C++/Rust SDK + musl/libc++ runtime |

The full image is the default desktop product; the `ferrum` alpha password is
`ferrum` (change it after first login). The BIOS and UEFI base images are
byte-identical by design and remain lean serial-console/recovery images.

See [CHANGELOG.md](CHANGELOG.md) for the short version history. Build assets
yourself with `tools/alpha_release.py`; the release gate is
`tools/release_gate.py` plus the focused gates named above. Release notes record
the exact source commit, gate log paths and known blockers.

---

## Roadmap

Near-term work is intentionally concrete:

1. **Firefox:** e10s content paint, guest NSS SQL open, input/IME, a real
   external-site gate, GPU process. No parity claim until the gates exist.
2. **Desktop:** layer-shell/xdg-decoration, multi-output, IME/accessibility,
   a Wayland-native settings/portal story; promote the installable nested
   Hyprland/Sway sessions to a real GBM/EGL/dmabuf and DRM atomic-modeset
   desktop.
3. **Filesystems:** kernel fsck repair, quotas, writable snapshots/rollback,
   checksummed COW metadata work for FFS2 v2.
4. **Network:** TLS for `pkg`, DHCPv6/MLD, broader IPv6, hardware NIC
   validation, WiFi beyond the AR9271 M0 scaffold.
5. **Kernel:** native ASLR/KASLR, KPTI, IOMMU, NUMA/hotplug, better SMP
   balancing, more Linux ABI parity with tests.
6. **Performance:** rerun the matched ABI suite on KVM and real hardware,
   publish the raw data, and keep the native API honest about where it loses.

The detailed, evidence-linked gap list is [ROADMAP.md](docs/ROADMAP.md). The
preserved historical ledger is [AGENT_LEDGER.md](docs/AGENT_LEDGER.md); it is
not current feature documentation.

---

## Project layout

```text
boot/               BIOS stage1/stage2 + UEFI BOOTX64.EFI
kernel/src/         monolithic Rust kernel (no third-party crates, no libc)
kernel/ffs2_core/   in-tree FFS2 core used by the kernel
user/               freestanding native userland, desktop, compositor, browser
user/js/            native Boa runtime and DOM bridge
ffs2/               host-side FerrumFS2 format, mkfs, reader, fsck
hostfs/             host tool for FFS2 images (put/get/ls/check)
third_party/        vendored Boa, rustls/TLS and pinned reference renderers
system/             fonts, firmware blobs, packaging assets
tools/              image builders, SDK, toolchain, release gate, charts
tests/              serial suites, QMP gates, fixtures, evidence
docs/               architecture, ABI, FS, desktop, browser, security, media
```

---

## Contributing

FerrumOS is an alpha and the maintainers are strict about evidence:

1. Build with `make`; run the focused gate for the subsystem you touch.
2. Add or update the test **before** the claim. A target that was not run is
   not evidence.
3. Keep kernel/userland freestanding: no third-party kernel crates, no libc in
   native programs, no Linux VM shortcuts.
4. For media, use a real QMP/serial capture and add a provenance row to
   [docs/MEDIA.md](docs/MEDIA.md). Synthetic screenshots are rejected.
5. Do not add per-milestone documents; update the owning document in `docs/`.
6. Keep the 16 MiB base, 64 MiB image bound and the Linux low window intact;
   re-measure `__stack_top` after driver work.
7. Run `make check-docs`, `make verify` and the relevant gate before opening a
   pull request.

Bug reports are most useful with the exact command, firmware path, QEMU
version, serial log and whether the host had KVM. Please include the output of
`run /bin/status --json` — it is the shortest machine-readable system snapshot we have.

---

## License

MIT. See [LICENSE](LICENSE). Vendored components keep their own licenses under
`third_party/` and `system/fonts/licenses/`; the Spleen console font is
BSD-2-Clause, and the staged Firefox bundle is not committed.

## Acknowledgements

FerrumOS stands on a lot of excellent free software: Rust, Boa, rustls,
RustCrypto, musl, LLVM/Clang, GNU binutils, Mesa, Wayland, Xwayland, GTK,
GNOME Shell, Firefox, QEMU, OVMF and the Spleen/DejaVu/Noto/Droid font
projects. They are used as tools, references or Linux-ABI payloads; they are
not the FerrumOS kernel or native desktop.

<p align="center"><sub>Built in the open. Tested under QEMU. Not a Linux distribution.</sub></p>
