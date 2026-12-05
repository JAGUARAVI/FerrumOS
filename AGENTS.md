# AGENTS.md

FerrumOS is a from-scratch monolithic x86_64 OS: a `no_std` Rust kernel
linked at physical `0x01000000` (16 MiB, immediately above the Linux low user
window) with a 64 MiB image+stack growth bound, freestanding Rust userland,
BIOS+UEFI loaders, and 512 MiB sparse hybrid disk images. It is not a Linux kernel and does not use a Linux
VM. QEMU is only the test machine for FerrumOS itself.

## User direction (do not dilute)

The user's explicit steering for this repository:

- Build a **mature general-purpose OS intended to replace Linux**, not a demo
  or a toy. Completing a checklist is not permission to stop refining.
- **Target real x86_64 hardware.** QEMU is the test bench, never a substitute
  for hardware-oriented design. Do not hide behind QEMU-only shortcuts.
- The browser target is **native Firefox/Zen** with modern JavaScript. The
  in-tree browser, ES5 subset, QuickJS and Boa are interim steps; never present
  them as Firefox parity.
- Desktop environments must be taken seriously: native desktop work is real,
  but Hyprland/GNOME/KDE require Wayland/X11, libinput/evdev, DRM/GBM/EGL,
  D-Bus and a PTY.  `user/desktop/` is the native-ABI Wayland desktop M1
  (toolkit, wallpaper, panel/clock, launcher, taskbar, live toplevels, drag/
  focus/raise/configure-snap resize/maximize, and a System/Network/Appearance/
  About Settings app), gated by `make test-desktop` and
  `make test-settings-gui`; the `gui` shell command on the shipped image is
  gated by `make test-gui-shell`, which boots with the default QEMU machine
  (no virtio-gpu) and requires the desktop in QMP pixels.
  `user/wayland/` is a bounded **minimal `wl_shm`/xdg-shell compositor core**
  with native AF_UNIX/SCM_RIGHTS/memfd/DRM/evdev, a native Rust client and a
  real `libwayland-client` proof (`make test-wayland-native`).  An opt-in
  tiling mode (`--tiling`, master/stack, four workspaces, gaps/borders and
  keybinds) is gated by `make test-wayland-tiling`; it is still not
  Weston/Sway/GNOME/KDE/Hyprland/GTK-desktop parity and has no GBM/EGL,
  dmabuf, layer-shell/xdg-decoration, IME/accessibility, multi-output or
  toolkit-desktop integration; bounded popups/subsurfaces and a text
  clipboard exist. See `docs/DESKTOP.md`.
- Filesystems must be mature: mount multiple filesystems, add real on-disk
  formats, and design FerrumFS2 (checksummed COW metadata, extents, snapshots,
  permissions, crash consistency) without overclaiming. POSIX claims require
  POSIX tests.
- The **native ABI must beat the Linux ABI** on measured workloads. Use
  benchmarks, vDSO/process/file API improvements and before/after evidence;
  never claim "faster" without the same workload and a baseline.
- The process/file API should improve on Linux, not merely copy it: dynamic
  fd tables, refcounted open-file descriptions, process handles, batched
  io_uring-like completion rings, page cache and zero-copy where honest.
- Work in **parallel subagents with isolated durable worktrees**
  (`$HOME/ferrum-worktrees/<lane>`; never `/tmp` for source), give each an
  exclusive file scope, and merge only tested, owned files. Each lane commits
  before long tests so an interrupted agent cannot lose its work. Never let
  two agents edit the same live tree concurrently.
- **No unverified claims and no cut corners.** If a milestone fails, report
  the exact blocker, command/log and smallest next step. A test that was not
  run is not evidence.
- **Maintain git.** Commit coherent, tested milestones; keep build outputs,
  vendored targets, fetched tarballs and scratch images ignored. The repo is
  the source of truth, not a temporary workspace.

## Build and test

- Put the toolchain on PATH first: `export PATH=$HOME/.cargo/bin:$PATH`, and
  keep `/usr/sbin` on PATH (`mkfs.vfat` lives there). Do not export
  `CC`/`LD`/`RUSTFLAGS`; the build scripts use those variables and the defaults
  are correct.
- Full build: `make` (userland -> embedded initrd -> kernel -> loaders ->
  `build/ferrum-bios.img`, `build/ferrum-uefi.img`). Use `make`, not raw
  `cargo build`, when userland/initrd changed.
- Focused: `make kernel`, `make image`, `make hostfs`, `make test-bios`,
  `make test-uefi`. BIOS needs 32-bit `gcc`/`ld`/`objcopy`; ESP needs `mtools`
  + `mkfs.vfat`; the kernel needs the `x86_64-unknown-none` target. UEFI needs
  `clang`, `lld-link`, `llvm-objcopy`; OVMF is expected at
  `/usr/share/edk2/x64/OVMF_{CODE,VARS}.4m.fd`.
- Core suites: `make test` (mock selftest + BIOS + UEFI, 36/36 each),
  `make test-smp`, `make test-fs`, `make test-4kn`, `make test-net`, `make test-net-msix`, `make test-net-vlan`, `make test-linux`,
  `make test-threads`, `make test-aslr`, `make test-browser`, `make test-usb`,
  `make test-usb-storage`, `make test-usb-hub`, `make test-wifi`,
  `make test-net-sockets`, `make test-perf`,
  `make test-settings`, `make test-settings-gui`, `make test-vfs-tools`, `make test-irq`, `make test-nativejs`,
  `make test-dom`, `make test-drm`, `make test-wayland`,
  `make test-libwayland`, `make test-shell`, `make test-bash-plugins`,
  `make test-exec`, `make test-native-linux`, `make test-nativepty`,
  `make test-nativeabi`, `make test-nativedyn`, `make test-fonts`, `make test-shelljobs`, `make test-shell-edit`, `make test-userland`, `make test-cwd`, `make test-sdk`,
  `make test-sdk-guest`, `make test-ipv6`, `make test-ipv4-frag`,
  `make test-audio`, `make test-audio-alsa`, `make test-pkg`, `make test-largefile`, `make test-dbus`,
  `make test-blitz`, `make test-blitz-host`, `make test-blitz-uefi`,
  `make test-desktop`, `make test-browser-tls`, `make test-browser-http2`, `make test-browser-native`,
  `make test-browser-native-abi`, `make test-webview`, `make test-net-e1000e`,
  `make test-browser-img`, `make test-auth` (host auth primitives +
  credprobe/shadowprobe/login/su/passwd/prompts on BIOS and UEFI),
  `make test-pam` (native libpam.so.0 + twenty-one module DSOs + a real
  dynamically linked C client, including a shadow password change),
  `make test-pam-session`
  (the same client against a GNOME-shaped stack plus the real DM and logind on
  BIOS and UEFI), `make test-pam-maturity`
  (pam_access/pam_time/pam_group/pam_mkhomedir/pam_faildelay/pam_faillock
  unlock and pam_unix `remember=N` through the same real C client on BIOS and
  UEFI), `make test-dm`
  (boot-time greeter -> PAM -> kernel/logind session -> desktop ->
  `loginctl` -> logout, QMP pixels/keys), `make test-dm-hyprland`
  (a real `ferrum-hyprland` `.fpkg` installed by the guest `pkg` manager into
  a fresh FFS2 image, reboot, DM -> installed descriptor -> Hyprland, logout
  to a painted greeter, then logind poweroff) and `make test-dm-sway`
  (the same installable-session login lane for the fully package-installed
  `ferrum-sway` closure: Sway 1.9/wlroots pixman, swaybg wallpaper and a
  GTK3 session client, with logind poweroff), `make test-dm-gnome`
  (the same installable-session login lane for the `ferrum-gnome-46.2` v2
  package: GNOME Shell/Mutter/GJS on virgl, QMP top bar/wallpaper, input,
  clean logout, `pkg verify`, logind poweroff and fsck), and the DM scans installed
  `wayland-sessions`/`xsessions` descriptors and revalidates the selected id;
  a descriptor whose `TryExec` is absent is correctly filtered out.
  `make test` does NOT cover FS, networking, Linux ABI, browser, desktop, USB,
  Boa, DOM or DRM; run the matching target for the subsystem you changed.
- In a fresh worktree under `$HOME/ferrum-worktrees`, run
  `tools/worktree-seed.sh $HOME/ferrum-worktrees/<stream>` to
  reuse `build/boa`, `build/tls`, `build/diskbin`, `ffs2/target` and
  `hostfs/target` instead of rebuilding them.  Test workdirs default to
  `/dev/shm` via `TEST_TMPDIR`; `tools/qemu-slots/qemu-system-x86_64` admits at
  most `QEMU_SLOTS` (default `min(4, nproc)`) TCG guests and adds `tb-size=256`, which
  measured 26.38 s -> 18.47 s boot-to-shell.  See `docs/BUILDING.md`.
- `make test-nativejs` / `make test-dom` build the vendored no_std Boa engine
  and inject the 3.05 MiB `/disk/bin/js` runtime into FFS2; they are not
  part of the embedded initrd. The engine build needs the Rust `rust-src`
  component and the vendored crates under `third_party/boa/vendor`.
- Fonts are a system asset: `system/fonts/` is the source of truth.  The
  kernel/native/console table `kernel/src/font.rs` is generated from
  `system/fonts/spleen-8x16-ibm-437.bdf` (Spleen, BSD-2-Clause) with BDF
  support in `tools/font2rs.py`; do not restore the old GPL
  `default8x16.psfu` data.  `system/fonts/*.ttf` (DejaVu, Noto, Droid) are
  staged into `/disk/fonts` by the default FFS2 image and the Firefox/GTK
  image builders, with `system/fonts/fonts.conf` aliases and per-family
  licenses under `system/fonts/licenses/`.  Run `make test-fonts` after any
  font or fontconfig change; `tools/font2rs.py --check` must stay clean.
- `user/programs/*.rs` is auto-discovered by `user/build.sh`, but
  `user/browser/*.rs` and `kernel/src/font.rs` are not in `USER_SRCS`. After
  editing them run `./user/build.sh`, then `rm -f build/initrd.img
  build/kernel.bin && make`; otherwise the embedded initrd/kernel stays stale.
- `make test-linux` needs host `gcc` with static and dynamic libc; it builds
  static and dynamic glibc probes and injects them, `ld-linux-x86-64.so.2` and
  `libc.so.6`, into a temp FFS2 image. `make test-browser` needs Pillow
  (`PIL`) and `nc`. It drives the virtio-tablet through a second QMP socket
  because QEMU 8.2 HMP has no `input-send-event`; PS/2
  `mouse_move`/`mouse_button` is only the fallback when `info mice` has no
  tablet. See `docs/DRIVERS.md`.
- Alpha release assets are assembled by `tools/alpha_release.py`
  (base/desktop/Firefox images, optional `.fpkg` repo, `SHA256SUMS`,
  opt-in GitHub pre-release) and the final suites by
  `tools/release_gate.py`; `docs/PACKAGING.md` is the asset manifest.
- Serial expectations live in `tests/cases.txt`; the harness itself is
  `tools/test_qemu.py` (supports `--selftest`, `--commands`, `--screenshot`).
  For one focused case use `--commands FILE` from the repo root; keep
  `shutdown` last inside a cases file (console EOF is the clean end).
- On this workspace `/dev/kvm` is absent, so QEMU runs TCG and is slow. Serial
  output can arrive after the harness has moved on; rerun a one-off
  `run /bin/bench` failure before debugging the kernel.
- `make test-gui` is opt-in/flaky under TCG (burst serial input delivers only
  the first character). `make test-browser` is the reliable interactive GUI
  regression.
- `make verify` now discovers the MBR ESP/FFS2 extents, validates the
  stage2 header, kernel non-overlap and FAT32 ESP contents, and checks both
  `ferrum-bios.img` and `ferrum-uefi.img` (21 checks each).
- Disk-image targets do not track `tools/mkdisk.py` or
  `tests/net/fix_layout.py`; delete `build/ferrum-*.img` after editing either.

## Hard kernel invariants

- Boot init order is load-bearing: `vmm` -> `pmm` -> `heap` ->
  `gdt/idt/linux::init` -> drivers/VFS -> `sched`. PMM/page tables need the
  identity map, Linux spawn needs the heap, and SYSCALL MSRs need the GDT.
- The kernel is loaded non-relocatably at physical `0x01000000` (16 MiB); both
  loaders jump there and the Linux low `4..16 MiB` user window depends on it.
  `kernel/linker.ld` asserts the 16 MiB base and a 64 MiB image+stack bound
  (`__stack_top <= __kernel_start + 0x04000000`). Current `__stack_top` is
  `0x2283000` and `__kernel_end` `0x2203000` (10,728,776-byte raw kernel
  image; the linked `__kernel_start..__stack_top` span is `0x1283000`).
  Re-measure after each driver/merge; the size and addresses are not constants.
  The PMM excludes the linked `__kernel_start..__stack_top` range and the
  loader's full 16–80 MiB `kernel_size` reservation and fatals on overlap, so
  metadata lands at 80 MiB on the usual guest. Do not
  move the base without updating both loaders, `tools/mkdisk.py`, and the
  Linux PML4 kernel mapping.
- The old 2 MiB `.text` NX rule is obsolete: Linux PML4 splits the kernel
  range into supervisor 4 KiB pages, text RX, rodata R+NX, data/BSS/stack
  RW+NX. Never mark kernel pages USER. Keep large tables on the heap.
- PMM manages all usable RAM up to a 64 GiB design ceiling (12 GiB tested)
  with an order-based buddy allocator (orders 0..24) and per-CPU order-0
  caches, backed by a dynamically placed allocation bitmap plus per-page state
  and per-order block bitmaps. It reserves physical `4..16 MiB` for the Linux
  low window and the 16..80 MiB kernel window. Kernel objects must never be
  placed in the Linux window. The kernel identity map is 0..8 GiB with
  2 MiB pages plus 8..64 GiB with 1 GiB pages (2 MiB fallback) and
  `phys_to_virt(pa)==pa`; Linux task PML4s are separate and map 0..4 MiB and
  16 MiB..1 GiB with 2 MiB supervisor pages, 4..16 MiB as the private user
  window, and 1..64 GiB with 1 GiB supervisor pages.
  `pmm::free_pages` refuses and counts reserved pages/double frees; never free
  a reserved PA. See `docs/MEMORY.md` and `make test-pmm`.
- SMP M1: the BSP brings up up to four APs from MADT with INIT-SIPI-SIPI
  (xAPIC only, AP trampoline at physical 0x8000).  Each CPU has its own
  GDT/TSS, kernel stack, GS-based `PerCpu`, LAPIC timer and idle task.  One
  global `SchedLock` protects the run queue; ring-3 tasks and the shell are
  BSP-pinned.  No x2APIC/NUMA/hotplug/load-balancing/Linux-task SMP and no
  physical-hardware claim.  See `docs/SMP.md`; test with `make test-smp`.
- Kernel ABI and Linux ABI are different. Native user code has two entries
  into the same table: ABI v2 `syscall` (preferred; `user/userlib.rs`) and
  legacy `int 0x80`; numbers are in `kernel/src/syscall.rs`, current 0-109
  (66 retired; 93 and 95-96 are reserved gaps; 83-97 are native
  fork/threads/memory; 98-101 are the auth credential/session/audit/peercred
  block; 102 is native `netctl` GET/DHCP/SET, 103 is the UTS `hostname`
  GET/SET, 104 stays reserved for networking, 105 is versioned `stat_meta`,
  106/107 are the native per-task `chdir`/`getcwd`, 108 remains reserved, 109
  is the kernel-mediated ICMP echo client `PingReq`/`PingResp`
  (`/bin/ping`), and 110-127 remain reserved).
  Linux tasks use `syscall`/`sysret` with numbers in
  `kernel/src/linux_abi/numbers.rs` and the live match in
  `kernel/src/linux.rs`. `Task.abi` gates both entries; do not mix tables.
- Native user images have three shapes: legacy static `ET_EXEC` at
  `0x10000400000` (1 TiB + 4 MiB); static-PIE `ET_DYN` at the same base,
  relocated in place by the kernel (`R_X86_64_RELATIVE` only); and dynamic
  `ET_DYN` with `PT_INTERP=/bin/ld-ferrum` (loader at +4 MiB, executable at
  +8 MiB).  `user.ld`/`user/native_ld` emit split R+X text/rodata and R+W
  data/bss `PT_LOAD`s.  `user/validate.sh --mode static|pie|dso|interp`
  validates each shape; static/default remains 1 MiB (browser 6 MiB, Boa
  `/bin/js` 8 MiB).  The native loader resolves `DT_NEEDED` against
  `/lib:/disk/lib:/bin:/disk/bin` with SysV hash and RELA relocation types
  `NONE/RELATIVE/64/GLOB_DAT/JUMP_SLOT`; eager binding is the default and lazy
  is opt-in.  Native `SYS_MPROTECT` (94) is the guard-page subset only:
  `PROT_NONE` converts an untouched demand-zero page to a guard, and every
  other protection value returns `ENOTSUP`, so there is no general
  `mprotect`, no RELRO, no `dlopen`, no symbol versioning, no `rpath` and no
  native ASLR; loop `SYS_MMAP_AT` and the high arena are still planned.
  `make test-nativedyn` covers static,
  static-PIE and dynamic spawn/exits; `mkinitrd.py` still packs only static
  images and the test injects dynamic probes into FFS2.  Linux tasks are marked
  with `Task.abi` and use `linux::spawn`, not `user::spawn`.
- Linux low images live at `4..16 MiB`. Linux tasks get a private PML4 built
  fresh; never copy kernel PML4[0] (its 4..16 MiB huge identity page would
  shadow the user window). Switching CR3 must invalidate global TLB entries
  (the scheduler toggles `CR4.PGE`) or the kernel identity map shadows user
  pages.
- Linux initial stack: two NULL terminators (argv and envp), auxv in memory
  order ending in `AT_NULL`, `%rsp` 16-byte aligned. `task_start_user` clears
  the general registers (RDI/RSI are set to argc/argv); a leaked kernel `RAX`
  (observed as CR4) corrupts glibc exit handlers.
- The initrd and `compat/artifacts/linux-hello` are compiled into the kernel
  via `include_bytes!`; both must exist before `cargo build`. The Makefile
  builds them; do not delete them by hand.

## Linux / browser boundary

- `make test-linux` proves a static ET_EXEC at `0x400000`, a static glibc
  hello, dynamic ET_EXEC and PIE glibc hellos through the in-tree ld.so at
  `0xE00000` with `brk` capped below `0xDFF000`, and high mmap;
  `make test-threads` proves glibc pthreads
  (clone/futex/TLS/condvar/timedwait) natively. Host-only ABI models live in
  `kernel/src/linux_abi/`
  (`dispatcher`, `fd`, `auxv`, `signal`, `proc`); only `linux_abi::elf`
  validation is used by the live loader. The live syscall match is in
  `kernel/src/linux.rs`. See `docs/LINUX_ABI.md`.
- `Task.abi` selects both the address-space teardown path and the syscall
  table gate. Linux tasks must use `syscall`; native tasks may use v2 `syscall`
  or legacy `int 0x80`. Cross-table calls return `ENOSYS`.
  Linux threads have per-task `fs_base`/TLS, shared fd/brk/mmap state via the
  group leader, and an address-space refcount; futex wait can block.  Linux
  and native ring-3 tasks are BSP-pinned while `sched.rs` uses per-CPU
  current/idle state; the syscall entry path is not cross-CPU reentrant.
- Linux ASLR M1 is implemented: per-exec randomized stack base, high-mmap
  cursor, PIE/ET_DYN load bias and ld.so base, bounded within the low-window
  and high-arena invariants. `personality(ADDR_NO_RANDOMIZE)` and the
  deterministic fallback are honored through exec/fork/clone. `make test-aslr`
  proves variation for static/PIE/dynamic shapes and fixed layouts under
  `ADDR_NO_RANDOMIZE`. Static ET_EXEC stays at `0x400000`; there is no KPTI,
  kernel-stack/vDSO randomization, full Linux `mmap_rnd_bits` parity or
  hardware evidence.
- Dynamic ET_EXEC and PIE main images through ld.so work, with file-backed
  `mmap` and a 256 MiB high arena above 4 GiB. Anonymous mappings are
  demand-paged with zero-fill faults and COW `fork`; file-backed maps are
  cache-backed/lazy via the bounded RAM-derived 32–192 MiB page cache, but the ELF loader
  remains eager. A bounded read-only `/proc` layer synthesizes live
  process/system files per open without VFS nodes. See `docs/MEMORY.md` and
  `docs/LINUX_ABI.md`. Glibc pthreads work (clone/futex/TLS). `fork`/`vfork`/`execve`,
  wait4, basic signals, pipes/poll, epoll (level, edge and one-shot),
  eventfd/timerfd/signalfd, AF_UNIX/SCM_RIGHTS, memfd/MAP_SHARED and
  PTY/job-control are implemented; seccomp strict and classic-BPF filter
  modes, `PR_SET_NO_NEW_PRIVS`, mount/UTS/PID/IPC namespaces, GTK3/GTK4
  toolkit windows and a bounded file-backed page cache are implemented; X11
  remains absent, while the Firefox 160.0.1 Wayland window M1 now maps a
  blank `about:blank` xdg_toplevel on the merged BIOS/QEMU TCG image
  (q35/virtio-gpu, 1280x800 QMP pixels); the opt-in
  `make test-firefox-window-page` stage loads the local
  `file:///disk/window-page.html` fixture in the same non-headless toplevel and
  proves its three large red/green/blue blocks, white band and dark text from
  QMP pixels.  The about:blank window runs the real Linux content sandbox at
  level 3 (seccomp-bpf + broker): the live `Web Content` leader reports
  `Seccomp: 2` and `NoNewPrivs: 1`, `MOZ_DISABLE_CONTENT_SANDBOX`/
  `MOZ_FORCE_DISABLE_E10S` are unset, and the recorded frame has 58 sandboxed
  tasks.  The page-cache reverse-map reclaim fix (`6ffb3056`) removed the
  content-frame stall: the local-page stage now paints under the same
  sandboxed e10s path (`tests/firefox/evidence-2026-11-28-mmapfix/`, one
  `file:// Content` process, Seccomp 2, 189588/189036/170940 block px); the
  single-process launcher flag remains diagnostic only.  `make
  test-firefox-window-nss` now **PASSES** on BIOS/q35/TCG: the guest completes
  a mutual-TLS GET with client cert `CN=FerrumOS NSS Client`, QMP shows the
  trusted-HTTPS fixture (189588/189036/110556 block px, 88.14% white band,
  17466 text px) and the content process reports `Seccomp: 2`/
  `NoNewPrivs: 1`.  The run copies the FFS2-seeded profile to `/tmp` with
  `pkcs11.txt` `configdir='/tmp/profile'` (8.49 s, zero lazy FFS2 commits);
  direct FFS2 profile writes showed 35–58 s commits and timed out.  A pinned
  real FFmpeg 7.1 `libavcodec.so.61` is staged in `/disk/lib`; the headless
  `make test-firefox-audio-headless` stage then plays the 784 Hz WAV through
  native PulseAudio v20 and QEMU's HDA capture (RMS 4073, 250.88x
  neighbour-bin dominance).  That audio PASS is **non-sandboxed** and headless
  (no QMP-pixel/toplevel claim); the sandboxed `window-audio` gate still
  reaches `PLAYING`; a 2026-11-30 merged-kernel check reaches the content/media
  utility and the state server states but gets no Pulse client/stream and a
  44-byte WAV, and Firefox's clean exit after the headless screenshot is not
  observed.  GPU sandbox/process remain
  disabled.  The disposable window
  profile bypasses Firefox's first-run Terms-of-Use/data-reporting modal (its
  subdialog does not paint and its 50% backdrop would dim the page).  These
  stages do not prove network-page render parity, Zen/WebKit/Chrome, input,
  GPU or physical-hardware behavior. Firefox 160.0.1
  `firefox-bin --version` passes on the tested BIOS + virtio-blk + FFS2 and
  BIOS + ATA paths and
  Firefox gets a writable profile; guest NSS cert/key use is proven for the
  test CA/client identity, while public-Web-PKI and Zen remain outside scope.
  ATA bus-master DMA is active (`ata0m: bus-master DMA enabled`, first DMA
  read ok); the old PIO stall is gone. Current main (native dynamic + shell UX
  + epoll refs) passes the headless about:blank stage on BIOS with a 1200 s
  timeout: 1366x768 blank PNG, exit 0, shell returned, 120 NSS roots. The
  combined page-cache+FFS2 build passed the local three-colour page stage:
  1366x768, 8.6% non-background, exit 0, shell returned. The AF_UNIX peer-close
  fix reduces the old warnings to one non-fatal EPIPE line; no Chromium pipe
  error remains. That is headless local-page pixels and the blank Wayland
  window M1; the opt-in `window-page` stage adds local page pixels inside the
  toplevel, not a network-page or Firefox render-parity claim. A 1200 s
  pre-page-cache page command still timed out in FFS2 commit/refcount work; a
  180 s run never reached userspace. No network-page or render-parity claim.
  See `docs/COMPAT.md`,
  `tests/firefox/README.md`, `tests/firefox/evidence-2026-11-24/` and
  `tests/firefox/evidence-2026-11-30-audio-nss/`.
- QuickJS 2024-01-13 (static glibc, 2.17 MiB) runs **ES2020** through the
  Linux ABI at `linux /disk/bin/qjs`; `tests/javascript/qjs_test.py` proves
  classes, BigInt, generators, typed arrays, promise microtasks and a 16 MiB
  `ArrayBuffer` via high mmap, all exit 0. Boa 0.21.1 (static glibc, 3.93 MiB)
  likewise runs an ES2024 probe via `python3 tests/javascript/boa_test.py`.
  Neither is linked into the in-tree browser as a Linux binary.
- **Native Boa** is a separate no-ABI runtime: `third_party/boa/vendor` plus
  a `std` shim shadows sysroot std, `user/js/` provides a 3.05 MiB
  `/disk/bin/js`, and `make test-nativejs` / `make test-dom` prove ES2024
  language, timers/fetch/storage, DOM/events and Boa-DOM → browser paint. It
  uses the native ABI only. M4 live Boa page-script execution in the browser is
  still partial (file-based DOM bridge); do not call it Firefox parity.
  Engine comparison and porting notes are in `docs/BROWSER.md` and
  `third_party/boa/PORTING.md`.
- Wall-clock time comes from the CMOS RTC, cached at first use and advanced
  by the PIT; Linux `CLOCK_REALTIME`, `gettimeofday`, `time` and file mtimes
  use it, while `CLOCK_MONOTONIC` remains uptime. `tests/linux/time_probe.c`
  proves a post-2020 realtime clock and working `nanosleep`.
- Classic DAC credentials are implemented (K-18 M1): per-task
  uid/euid/suid/fsuid, gid/egid/sgid/fsgid, 16 supplementary groups and umask;
  Linux `set*id`/`get*id`/groups/umask/chmod/chown syscalls; VFS X/R/W checks
  with sticky directories and root execute-bit semantics.  FFS2 persists
  mode/uid/gid through its inode codec, FAT32 cannot persist metadata,
  and memfs/initrd metadata is volatile.  `/etc/passwd`,
  `/etc/group` and NSS `files` are read-only initrd data; the writable auth
  database is the FFS2 `/disk/etc` seed (`shadow` 0600 root:root, Argon2id
  v19 m=31 MiB t=3 p=1 in the TCG profile).  Five per-thread Linux capability
  sets, `capget`/`capset`, xattrs and POSIX ACL storage/inheritance and
  ACL-aware VFS checks are implemented; the VFS `AuthView` reads the live
  effective set through a provider installed by `linux::init`, so a `capset`
  drop is observed.  Native `Principal`/`ProcessCred`/`ThreadCred`/`Authority`
  side tables, sessions and a kernel audit ring are exposed at native
  98-101; Linux `execve` applies setuid/setgid bits, suppresses them under
  `no_new_privs`/`nosuid`, publishes real `AT_UID/EUID/GID/EGID/AT_SECURE`,
  and `prctl` supports KEEPCAPS/securebits/ambient.  `login`, `su` and
  `passwd` use the shadow/Argon2id userland; `/disk/bin/{su,passwd}` are
  04755 and native setuid exec is tested.  There is no Linux libpam ABI/dlopen, LSM,
  user namespace, TPM/keychain, tamper-proof audit or claimed security
  parity; the serial console still starts as an unauthenticated root shell.
  See `docs/SECURITY.md`; test with `tests/linux/perm_probe.c`,
  `tests/linux/sec_probe.c`, `tests/linux/passwd_probe.c`,
  `tests/auth/run.sh`, `make test-auth` (credprobe/shadowprobe).
- Freestanding native userland now includes `id`, `whoami`, `date`, `uname`,
  `env`, `sleep`, `df`, `free`, `ps`, `ifconfig`, `hostname`, `uptime`,
  `mount`, `umount`, `cp`, `mv`, `rm`, `mkdir`, `rmdir`, `touch`, `find`,
  `which`, `less` and the `edit` TUI in addition to the shell, browser and
  probes.  These use only the native ABI and are covered by the serial suite
  where listed; `make test-userland` drives the file tools and editor through
  real PTYs on BIOS and UEFI.
- `tools/ferrum-sdk/` is the **native C/C++/Rust SDK M1**: `ferrum-cc`,
  `ferrum-c++` and `ferrum-rustc` drive the host clang/rustc with a
  freestanding flag set, the SDK `lib/ferrum.ld`/`ferrum-tls.ld` scripts,
  `lib/crt0.S` and `libferrumc.a`/`libferrumcxx.a`, and emit the same static
  native ET_EXEC at `0x10000400000` the in-tree userland uses (two PT_LOADs,
  optional PT_TLS, no PT_INTERP/PT_DYNAMIC/NEEDED, no Linux syscall).  The
  libc subset is syscall-backed (`write/read/open/close/lseek/stat`,
  `mmap/munmap`, `malloc/free`, `printf/puts`, string/memory, ctype,
  `clock_gettime`, `spawn/wait/kill`); the C++ runtime is `new/delete`,
  `__cxa_atexit`/`__cxa_finalize`, guard stubs and pure-virtual reporting with
  `-fno-exceptions -fno-rtti`; Rust uses the `x86_64-ferrum.json` target
  (`panic=abort`, no red zone, large code model) and the `no_std`+`alloc`
  `ferrum` crate.  `elfguard.py` rejects anything that is not static native
  ET_EXEC and requires every `syscall` to live in the SDK stubs.  The **full
  runtime** (`make sdk-musl`) vendors musl 1.2.5 (ISO C11 + POSIX) and LLVM
  18.1.3 libc++/libc++abi/libunwind, ported to the native ABI: exceptions,
  RTTI, pthreads, `std::thread`, `std::vector`/`string`/`map` all run on the
  guest.  **TinyCC 0.9.28rc runs inside the guest** at `/disk/bin/tcc` (523 KB
  static native ET_EXEC) with a guest sysroot at `/disk/lib/tcc`;
  `make test-sdk-cc` compiles and runs C from the guest shell on BIOS + UEFI.
  **Rust `std`** builds for a second `os=linux, env=musl` cfg target whose
  libc calls still land in the musl port (`make test-sdk-rust-std`).  Gates:
  `make sdk`, `make test-sdk` (host), `make test-sdk-guest` (BIOS+UEFI),
  `make sdk-musl`, `make test-sdk-cc`, `make test-sdk-rust-std`,
  `make test-sdk-full`.  Non-claims: an in-guest C++/Rust compiler, dynamic
  linking/`dlopen` for the musl runtime, package-repo integration or
  physical-hardware validation.  The SDK's TLS sample found and fixed a
  kernel gap: `map_tls` left the thread-pointer page itself unmapped, which
  broke `mov %fs:0`-style TLS access (clang large code model).  See
  `docs/TOOLCHAIN.md`.
- The kernel shell tokenizes quotes. Static/real **dash** and BusyBox `sh`
  now run pipelines, redirection and external commands through the Linux ABI:
  The Linux ABI has fork-like `clone`, `execve`, `wait4`, signals, epoll/
  eventfd/timerfd and `sendfile` on the dynamic fd table. Native PTY/session/signal
  and interactive job control (`jobs`/`fg`/`bg`/`kill %n`, Ctrl-Z,
  `wait_status`) and the TTY line editor/persistent history are implemented.
  The native `sh` default prompt is `ferrum:\u@\h:\w\$ ` (desktop PTY shows
  `ferrum:root@ferrum:<cwd>#`) and it has `help`/`clear` builtins; the
  low-level kernel monitor prompt remains `ferrum:/#` for harness compatibility.
  Arrays/`[[`, process substitution and traps remain. Shell details:
  `docs/SHELL.md`; process ABI: `docs/LINUX_ABI.md`.
- The working graphical browser is the in-tree ring-3 program:
  `run /bin/browser about:ferrum`; `make test-browser` exercises HTML/CSS,
  `file://`, HTTP, links, scrolling and screenshots. The shipping browser is
  **100% native ABI Rust** (native ABI v2) with its own DOM/HTML/
  CSS/JS (DOM arena, forgiving HTML, flex/box CSS, closures/prototypes/
  timers/events; `make test-browser-native`). `make test-browser-native-abi` enforces a static native ELF with no
  interpreter/dynamic libraries/undefined symbols and no Blitz/GTK/WebKit/
  ld.so/Linux-spawn hooks. `/disk/bin/webview` is an embeddable chrome-less
  view over the same DOM/CSS/JS engine (`make test-webview`), not a second
  browser. Blitz (A71) is a headless Linux-ABI reference
  renderer only and is never linked or invoked by `/bin/browser`. HTTPS uses
  a vendored `no_std` rustls 0.23 / pure-Rust RustCrypto provider
  (`third_party/tls`), webpki-roots and a kernel-CSPRNG/CMOS-clock bridge:
  SNI, chain/hostname/validity verification, ALPN http/1.1, redirects and an
  explicit TLS error page (no plaintext fallback). `make test-browser-tls`
  proves TLS 1.2/1.3, trusted/wrong-name/untrusted/expired certificates,
  protocol failure, redirects and recovery; see `docs/BROWSER.md`. This is
  integration-level evidence, not an independent security audit. A pinned
  headless Blitz renderer (Stylo/Taffy/Parley/Vello CPU) runs through the
  Linux ABI and produces a byte-identical host/guest 640x480 PPM, but it has
  no window, input, GPU, network, JavaScript or font fallback and is not the
  browser. Page `<script>` runs in the vendored no_std Boa 0.21.1 engine
  (`user/browser/boajs.rs`) with lexical scopes, closures, prototypes,
  classes, timers, events and synchronous external `<script src>` inlining;
  there is no asynchronous event loop or worker model. The older compact
  `user/browser/js.rs` interpreter remains an alternate, non-shipping build.
  It is not SpiderMonkey, V8 or JavaScriptCore.

## Storage drivers and kernel budget

- `kernel/src/hda.rs` is an Intel HDA playback + post-mixer sink-monitor
  capture driver (`/dev/audio`, 48 kHz S16LE stereo, CORB/RIRB, 16-entry BDL)
  with the bounded software mixer in `kernel/src/audio.rs`, tested by
  `make test-audio` with a QEMU WAV capture.  `kernel/src/alsa.rs` adds the
  Linux ALSA UAPI (`/dev/snd/controlC0`, `pcmC0D0p`, `pcmC0D0c`, `timer`) and
  a real `libasound.so.2` client path through the Linux ABI, tested by
  `make test-audio-alsa` (QEMU WAV frequency/volume/mute analysis); the native
  PulseAudio server/monitor and real libpulse path are tested by
  `make test-pulse`.  Capture is the post-mixer sink monitor, not an ADC:
  there is no microphone/line-in, codec capture widget, hardware capture,
  PulseAudio module ecosystem/PipeWire/dmix SHM transport, hotplug,
  HDMI/DP, USB/Bluetooth audio or physical-hardware validation.  Playback
  supports RW- and mmap-interleaved access (real `snd_pcm_mmap_writei`,
  REWIND/FORWARD, gated by `make test-audio-mmap`); one capture substream is
  available; a second capture or playback open is `EBUSY`, and there is no
  linked-stream support.
- `kernel/src/nvme.rs` (PCI 0x010802) is a single-queue driver with one
  MSI-X/MSI completion vector and a bounded polled fallback
  (`nvme irq on|off`); `kernel/src/ahci.rs` (0x010601) remains polled.  Both
  register block devices through the block layer and are mounted through the
  VFS by the scratch-mount tests; `/disk` remains the ATA/FFS2 boot partition.
  Tests: `tests/nvme/nvme_test.py`, `tests/irq/irq_test.py`,
  `tests/ahci/ahci_test.py`.
- Both handle 64-bit/48-bit LBA and DMA via physical addresses. They assume
  firmware left the IOMMU off, use one I/O queue/command slot, and do not
  support hotplug.  NVMe does not use MSI steering, multiple vectors per queue
  or interrupt coalescing; AHCI has no MSI.
- `kernel/src/usb.rs`/`usb_hid.rs` provide **xHCI + boot HID** keyboard,
  mouse and tablet on root ports and behind **USB 2.0 hubs** (`make test-usb`,
  `make test-usb-hub`), plus **USB mass storage** over Bulk-Only Transport
  (BOT): SCSI INQUIRY, TUR, REQUEST SENSE, READ CAPACITY(10)/(16),
  READ(10)/(16), WRITE(10)/(16) and SYNCHRONIZE CACHE. Storage registers as
  `usb0`.. in the block layer with MBR/GPT scan and mounts through the VFS
  (`make test-usb-storage`); the USB BOT path is 512-byte logical sectors only
  (4Kn USB is rejected), one LUN.  The shared block layer handles NVMe and
  AHCI 4Kn; `make test-4kn` exercises 4Kn NVMe and records the QEMU 8.2
  `ide-hd` 4K-LBA limitation. Hubs are enumerated with the class descriptor,
  downstream port power/reset and xHCI route strings; high-speed hubs get TT
  slot/port fields for low/full-speed children (multi-TT hubs run in
  single-TT alt 0). The PIT
  polls root `PORTSC` and hub `GET_PORT_STATUS`, hot-adds/removes HID and
  storage, and disables slots. Mounted storage removal reports EBUSY (explicit
  `usb remove`) or keeps the block device OFFLINE (physical unplug); see
  `docs/DRIVERS.md`. No EHCI/UHCI, SuperSpeed hubs, isochronous endpoints,
  UAS, multiple LUNs or MSI. Polled from the PIT; BAR0 is mapped uncached at
  `0xFFFF_C100_0000_0000`.
- The initrd is a **compressed FINITRD2/LZ4 container** decompressed at
  boot (`kernel/src/initrd.rs`, `tools/mkinitrd.py`); the raw kernel image is
  10,728,776 bytes (a 19.4 MB / 18.5 MiB linked `__kernel_start..__stack_top`
  span) and is linked at 16 MiB with a 64 MiB bound (`__stack_top` 0x2283000
  in this worktree). Check `nm` after drivers and keep large tables on the
  heap.
- ABI performance is measured by `tests/perf/run_bench.py`; see
  `docs/PERFORMANCE.md`. The Linux paths avoid per-call `Vec`
  allocations (`read_cstr`, `sys_read_file`, small `sys_write`,
  clock/ioctl/prlimit). Native `SYS_OPEN`/`SYS_UNAME` read `rdi`/`rsi`
  as documented; native ABI v2 uses `syscall`, not `int 0x80`.

## Filesystem maturity

- FFS2 is the only data-partition format in the hybrid images (384 MiB,
  `build/ffs2.img`, label `FERRUM`, MBR type 0x99) and at `/disk`; the ESP is
  FAT32.  The VFS mount table and block-device layer are an active
  workstream. The block layer scans MBR and
  GPT (protective MBR, primary/backup header and entry CRC, type-GUID mapping);
  backup-header recovery works.  Logical sectors may be 512 or 4096 bytes:
  GPT/MBR LBAs are in device logical sectors, FAT32 requires a matching 4K BPB,
  FFS2 maps one 4K block per 4Kn LBA.  USB BOT remains 512-byte-only;
  hotplug is still limited to USB.  FAT32 is the ESP/interchange format.
  Files >256 MiB work on FFS2 (`make test-largefile`).  See
  `docs/FILESYSTEM.md` and `make test-4kn`.  FFS2 persists mode/uid/gid in
  its inode codec; hostfs preserves host file modes on `--put`.
- `ffs2/` contains the host-only FerrumFS2 core: byte-level `FORMAT.md`,
  deterministic `mkfs.ffs2`, read-only reader, `fsck.ffs2 --check`, CRC32C,
  superblock ring, variable-key B-tree, extents, and a 21-check corruption
  suite. `docs/FILESYSTEM.md` records the on-disk format and the v2
  future-work boundary (checksummed COW metadata, refcounts, snapshots,
  permissions). The kernel FFS2 read-write path and persistent snapshots are
  implemented: COW commits,
  write/truncate/create/mkdir/rename/unlink/rmdir, strict writable mount
  validation, a power-cut matrix, `ffs2snap create|list|delete`, read-only
  `mount ffs2 ata1s@NAME /mnt/snap ro` with generation pinning; see
  `docs/FILESYSTEM.md`. Xattrs and POSIX ACL storage/inheritance are
  implemented; hard links/symlinks work. Quotas, LSM labels, fallocate,
  rollback/writable snapshots and kernel fsck repair remain incomplete.
- Host FFS2 tests: `tests/ffs2/run.sh`. Kernel FFS2 tests:
  `make test-ffs2` (read-only A32 matrix + `tests/fs/ffs2_rw_test.py`).
- NTFS is read-only M1 (`kernel/src/ntfs.rs`, `make test-ntfs`): boot-sector
  validation, MFT fixups/sequence numbers, `$ATTRIBUTE_LIST` extension
  records, signed runlists with sparse runs and valid-data-length zeros,
  `$INDEX_ROOT`/`INDX`/`$BITMAP` traversal and the `$UpCase` table.  A dirty
  `$Volume` is mounted read-only with a named warning; there is no write
  path, no `$LogFile` replay, no compression/encryption, no alternate data
  streams, no 4Kn support and no physical-media claim.

## Filesystem and network quirks

- The default `/disk` is a **384 MiB FFS2** partition (98,304 × 4 KiB
  blocks) in the 512 MiB hybrid image, built as `build/ffs2.img`.  FFS2
  supports >256 MiB files, COW metadata snapshots and 4Kn media; it has no
  journal, so crash safety is COW metadata plus the superblock ring.
- `/disk` is the persistent filesystem mount; FAT32 or FFS2 scratch volumes
  mount through the table; the initrd is read-only and `/tmp` is
  heap-backed; the VFS itself is capped at **1024 nodes**. `make hostfs`
  then `hostfs --image IMG --put HOST GUEST`, `--get GUEST HOST`,
  `--ls PATH` or `--check` edits/inspects **FFS2** images. It takes a raw
  FFS2 image, not the partitioned disk image: copy `build/ffs2.img` first.
  Use `ffs2-read`/`ffs2-write`/`fsck.ffs2` for the host FFS2 core. The legacy
  ATA driver uses PCI bus-master DMA with a PIO fallback
  (`tests/fs/ata_dma_test.py`); `make test-fs` uses `-M pc` because the i440fx
  primary IDE is the validated ATA path; the q35 `make run` path may not expose
  a drive. `make clean` removes `build/ffs2.img` and both hybrid
  images; delete them manually after an FS layout/format change if you are
  not running `make clean`, or they stay at the old size. `make hostfs`
  builds `hostfs/target/release/hostfs`. Keep `ESP_MB=64`; it must fit
  before the FFS2 partition.
- `virtio-blk`/`virtio-net` are modern virtio 1.0 PCI drivers on a
  shared transport; e1000 remains the preferred NIC when present. See
  `docs/DRIVERS.md`, `docs/NETWORKING.md` and `make test-virtio`.
- e1000/e1000e support one shared MSI-X notification vector (e1000e; polled
  fallback always available) and advanced TX descriptors for IPv4 TCP/UDP
  checksum insertion, with RX checksum verdicts and software fallback when
  the descriptor status is unknown. No per-queue vectors, steering,
  coalescing, TSO/LRO/RSS, hardware VLAN offload or IPv6 checksum
  offload; QEMU models only.
- e1000 is polled. `netd` applies `/disk/etc/ferrum/settings.conf` and runs
  one bounded 3000 ms DHCP attempt when carrier is up (never in IRQ/poll
  context); QEMU user-net leases the same `10.0.2.15/24`, gateway
  `10.0.2.2`, DNS `10.0.2.3`, and a down link defers the attempt to the
  existing link-up service. A failed boot DHCP keeps that static fallback.
  Native `SYS_NETCTL` (102) exposes GET/DHCP/SET and `SYS_HOSTNAME` (103)
  GET/SET; the native `settings` CLI/store is `/bin/settings` and
  `/disk/etc/ferrum/settings.conf`. The `dhcp` shell
  command performs a real DISCOVER/OFFER/REQUEST/ACK and replaces the address,
  mask, gateway and DNS at runtime; it parses lease/server options, `net`
  reports the remaining lease, and `dhcp renew` sends a renewal REQUEST
  without a new DISCOVER. `net set <ip> <mask> <gw> [dns]` configures them
  statically and `net arp [flush]` inspects/clears the cache. Ephemeral
  ports advance monotonically through 49152..65535 so a closed connection is
  not immediately reused while the peer still has it in TIME_WAIT. `ntp
  <server[:port]>` performs an SNTP request and updates the cached RTC/PIT
  wall clock. IPv4 UDP/ICMP fragmentation and reassembly are bounded to
  8192-byte datagrams, four slots and a strict overlap policy; TCP uses
  `TCP_MSS = 1200` and is not fragmented. Run `make test-ipv4-frag`. IPv6 has
  loopback, link-local, NDP and SLAAC paths plus Linux
  `AF_INET6`, with a bounded external QEMU-slirp TCP path tested when the host
  has a global address; DHCPv6, MLD, AAAA DNS and a general Internet-scale
  IPv6 claim remain absent. The bounded two-NIC table plus software 802.1Q
  VLANs (`kernel/src/netif.rs`, max 8 VLANs) provides per-interface
  DHCP/ARP/NDP/routing and `net ifaces/show/route` + `vlan add/del/list`;
  there is no bridging, bonding, QinQ, hardware VLAN filtering/offload or
  physical-NIC validation. `netd` reports two-sample link state. See
  `docs/NETWORKING.md`.
- `kernel/src/wifi.rs`/`usb_wifi.rs` are the AR9271/ath9k_htc **M0** scaffold:
  USB claim, firmware download through a VFS-staged blob, HTC service/WMI
  version handshake and a `wifi` shell command. The 51,008-byte
  `system/firmware/ath9k_htc/htc_9271-1.4.0.fw` blob is redistributable with
  its ClearBSD/NOTICE license but is **not** staged into the default image.
  M0 stops at WMI-ready: no scan, association, WPA2 key install, RF TX,
  packet RX or netd interface. QEMU has no AR9271 model and this host has no
  WiFi card, so the hardware path is unexecuted; no WiFi/physical-hardware
  claim. In-kernel mac80211/cfg80211 and GPL driver imports are rejected. See
  `docs/NETWORKING.md` and `docs/DRIVERS.md`.

## Documentation

- Trust executable sources over prose: `Makefile`, `tests/`, `tools/`, and
  `kernel/src/` are authoritative.
- `docs/README.md` is the index and records the status/evidence policy. The
  owning documents are: `ARCHITECTURE`, `BUILDING`, `SYSCALL_ABI`,
  `LINUX_ABI`, `FILESYSTEM`, `MEMORY`, `SMP`, `IRQ`, `NETWORKING`, `DRIVERS`,
  `GRAPHICS`, `DESKTOP`, `BROWSER`, `COMPAT`, `SHELL`, `USERLAND`, `SECURITY`,
  `PERFORMANCE`, `PACKAGING` and `ROADMAP`. Do not add per-milestone or per-agent
  documents. `docs/AGENT_LEDGER.md` is the preserved historical ledger and
  `docs/ABI_PERFORMANCE.md` the preserved A17/A13 measurement log; keep both,
  but do not treat them as current feature documentation.
- `tests/README.md` documents the serial harness. `compat/docs/*` is
  historical blocker data and may lag; the code and live tests win.
  `kernel/src/linux_abi/mod.rs` frames host-only models, not the live
  dispatcher; use `kernel/src/linux.rs` for live behavior.
- Kernel has no third-party crates and no libc; userland is freestanding Rust
  built with the host `rustc` but `-nostdlib`. Do not add kernel crates or
  link libc into user programs.

<!-- CODEGRAPH_START -->
## CodeGraph

In repositories indexed by CodeGraph (a `.codegraph/` directory exists at the repo root), reach for it BEFORE grep/find or reading files when you need to understand or locate code:

- **MCP tool** (when available): `codegraph_codegraph_explore` answers most code questions in one call — the relevant symbols' verbatim source plus the call paths between them, including dynamic-dispatch hops grep can't follow. Name a file or symbol in the query to read its current line-numbered source. If it's listed but deferred, load it by name via tool search.
- **Shell** (always works): `codegraph explore "<symbol names or question>"` prints the same output.

If there is no `.codegraph/` directory, skip CodeGraph entirely — indexing is the user's decision.

OpenCode puts the MCP server's key in front of each tool's name, so it lists this tool as `codegraph_codegraph_explore` where other agents list `codegraph_explore`; if the server is registered under another key, that key replaces the first `codegraph_`.
<!-- CODEGRAPH_END -->
