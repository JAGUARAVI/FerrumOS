# Firefox / Zen on FerrumOS: evidence-based feasibility

**Bottom line: Firefox and Zen do not run on FerrumOS today, and this
foundation does not make them run. There is no VM, no emulator and no
virtualization in the proposed path. The only honest route is a native Linux
x86_64 userspace ABI plus a Linux root filesystem, a display server and a
large set of kernel subsystems.**

This report separates three kinds of claims:

1. **Measured on the host Linux kernel** (Firefox 160.0.1 tarball, `ldd`,
   `readelf`, `strace`) — evidence about the browser, not about FerrumOS.
2. **Measured in the FerrumOS source tree** — what the kernel actually has.
3. **Design/plan** — what would have to be built, with explicit gates.

Nothing in this document is a claim that a browser process has executed on
FerrumOS.

Artifacts:

| file | contents |
|------|----------|
| `compat/artifacts/firefox-deps.json` | machine-readable ELF/dependency report |
| `compat/artifacts/firefox-deps.out` | JSON dump (same) |
| `compat/artifacts/firefox-version.txt` | host `firefox --version` output |
| `compat/artifacts/firefox-headless.log` | host headless screenshot run |
| `compat/artifacts/firefox-headless-strace-c.txt` | host syscall summary |
| `compat/artifacts/firefox-headless-syscalls.txt` | 100 unique syscall names |
| `compat/artifacts/firefox-libxul-ldd.txt` | 90-line library closure |
| `compat/artifacts/libxul-needed.txt`, `libxul-program-headers.txt` | raw ELF evidence |
| `compat/artifacts/firefox-bin-program-headers.txt` | PIE/interp/GNU_STACK evidence |
| `compat/artifacts/firefox-tarball.sha256` | tarball hash |
| `compat/artifacts/kernel-layout-check.log` | current FerrumOS low-memory facts |

---

## 1. Measured browser facts

### 1.1 Tarball

* Product: **Mozilla Firefox 160.0.1**, Linux x86_64, downloaded from
  `https://download.mozilla.org/?product=firefox-latest-ssl&os=linux64`.
* Archive: 87 MiB; extracted bundle: **331 MiB**.
* SHA-256 of the archive:
  `844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119`.
* Host used for inspection: Ubuntu 24.04, glibc 2.39, x86_64. The host is
  only a test bench; it is not the target.

### 1.2 `firefox-bin`

```
Type: DYN (Position-Independent Executable)
Entry: 0x62e3f
PT_INTERP: /lib64/ld-linux-x86-64.so.2
PT_LOAD count: 4, span ~0.6 MiB
GNU_STACK: RW (non-executable)
DT_NEEDED: libdl.so.2, libstdc++.so.6, libm.so.6, libgcc_s.so.1,
           libpthread.so.0, libc.so.6, ld-linux-x86-64.so.2
Symbol versions: GLIBC_2.17, GLIBCXX_3.4.19, CXXABI_1.3
```

The launcher is small; it `execve`s the real browser and loads `libxul`.

### 1.3 `libxul.so`

```
Type: DYN (shared object)
Size: 189,717,568 bytes (181 MiB)
PT_LOAD count: 4
PT_LOAD span: 190,404,224 bytes (~181.6 MiB)
TLS: 0x1678 bytes (plus .tbss 0x5b0)
GNU_STACK: RW
GNU_RELRO: present
DT_NEEDED: 49 direct entries
Symbol versions: GLIBC_2.17, GLIBCXX_3.4.19, CXXABI_1.3.7
```

The 181.6 MiB virtual span alone rules out the native FerrumOS 64 MiB user
window and the 4..16 MiB low window. Firefox must be loaded as PIE/shared
objects in a large high user address space.

The host test `elf_validator_accepts_real_firefox_binaries_if_available`
also feeds these two real files through the new
`kernel/src/linux_abi/elf.rs` validator with `LoadPolicy::LINUX_USER`:
`firefox-bin` is accepted as an `ET_DYN` with `PT_INTERP` and 4 loads;
`libxul.so` is accepted as an `ET_DYN` shared object with a 181.6 MiB span.
That proves the header/program-header checks handle the real shapes; it does
**not** prove relocation, mapping, `ld.so`, or execution.

### 1.4 Dependency closure

`ldd libxul.so` with the Firefox directory on `LD_LIBRARY_PATH` resolves
**90 libraries** on this Ubuntu host, with **no missing libraries**:

* bundled with Firefox: `libxul.so`, `libnspr4.so`, `libplc4.so`,
  `libplds4.so`, `libnss3.so`, `libnssutil3.so`, `libsmime3.so`,
  `libssl3.so`, `libfreeblpriv3.so`, `libmozsqlite3.so`, `libmozsandbox.so`,
  `libmozgtk.so`, `libmozwayland.so`, `libgkcodecs.so`, `liblgpllibs.so`,
  `libmozavcodec.so`, `libmozavutil.so`, `libmozinference.so`, ...
* system glibc: `libc.so.6`, `ld-linux-x86-64.so.2`, `libm.so.6`,
  `libdl.so.2`, `libpthread.so.0`, `librt.so.1`, `libresolv.so.2`;
* C++: `libstdc++.so.6`, `libgcc_s.so.1`;
* GTK/GLib: `libgtk-3.so.0`, `libgdk-3.so.0`, `libglib-2.0.so.0`,
  `libgobject-2.0.so.0`, `libgio-2.0.so.0`, `libgmodule-2.0.so.0`,
  `libatk-1.0.so.0`, `libatk-bridge-2.0.so.0`, `libatspi.so.0`;
* text/graphics: `libpango-1.0.so.0`, `libpangocairo-1.0.so.0`,
  `libpangoft2-1.0.so.0`, `libcairo.so.2`, `libcairo-gobject.so.2`,
  `libpixman-1.so.0`, `libharfbuzz.so.0`, `libgraphite2.so.3`,
  `libfreetype.so.6`, `libfontconfig.so.1`, `libgdk_pixbuf-2.0.so.0`,
  `libpng16.so.16`, `libjpeg.so.8`, `libbrotlidec.so.1`,
  `libbrotlicommon.so.1`, `libexpat.so.1`, `libfribidi.so.0`;
* display: `libX11.so.6`, `libX11-xcb.so.1`, `libxcb.so.1`,
  `libxcb-shm.so.0`, `libxcb-render.so.0`, `libXcomposite.so.1`,
  `libXdamage.so.1`, `libXext.so.6`, `libXfixes.so.3`, `libXrandr.so.2`,
  `libXrender.so.1`, `libXcursor.so.1`, `libXi.so.6`, `libXinerama.so.1`,
  `libXau.so.6`, `libXdmcp.so.6`, `libwayland-client.so.0`,
  `libwayland-cursor.so.0`, `libwayland-egl.so.1`, `libxkbcommon.so.0`,
  `libepoxy.so.0`;
* system services: `libdbus-1.so.3`, `libsystemd.so.0`, `libselinux.so.1`,
  `libmount.so.1`, `libblkid.so.1`, `libcap.so.2`, `libgcrypt.so.20`,
  `libgpg-error.so.0`, `liblz4.so.1`, `liblzma.so.5`, `libzstd.so.1`,
  `libz.so.1`, `libbz2.so.1.0`, `libffi.so.8`, `libpcre2-8.so.0`,
  `libbsd.so.0`, `libmd.so.0`, `libasound.so.2`.

The system-library portion of that closure is **47.5 MiB**; the browser bundle
is **331 MiB**. A rootfs with fonts, certificates, NSS DB, locale and a
display server will be larger. For comparison, the FerrumOS disk image is
**128 MiB** and the embedded initrd is **~1.2 MiB** in the current tree.

Required glibc/GLIBCXX versions are modest (glibc 2.17, GLIBCXX 3.4.19,
CXXABI 1.3.7), so a relatively old glibc is sufficient; the problem is the
size and the ABI surface, not a bleeding-edge symbol.

### 1.5 Zen status

Zen is a Firefox fork built on the same Gecko runtime and the same
GTK/glibc/dynamic-loader stack. This report did **not** download or inspect a
Zen tarball, so no Zen-specific numbers are claimed. The expected dependency
shape and blockers are the same as Firefox; treat the Zen path as "repeat the
Firefox gates with Zen's tarball" rather than as measured evidence.

### 1.6 Host startup evidence (not FerrumOS)

`firefox --version` on the host prints `Mozilla Firefox 160.0.1` and emits
only the expected sandbox warning (`unshare(CLONE_NEWPID): EPERM`; the host
container/namespace policy blocks it). A headless screenshot also succeeds:

```
MOZ_HEADLESS=1 firefox --headless --screenshot ff.png about:blank
*** You are running in headless mode.
PNG image data, 1366 x 768, 8-bit/color RGBA
```

This proves the **browser build is valid on Linux**, not that it can run on
FerrumOS or that a display path exists there.

`strace -f -c` of the headless run (host glibc) shows the real syscall
pressure:

| syscall | calls | why it matters |
|---------|------:|----------------|
| `futex` | 4427 | pthreads/locks; needs a futex implementation |
| `mmap` | 2237 | library/image/heap mappings; needs file-backed mmap |
| `mprotect` | 1810 | RELRO, segment permissions, JIT |
| `poll` | 2167 | main loop |
| `openat` | 1588 (411 errors) | rootfs + profile probing |
| `read` | 2423 | files/sockets |
| `close` | 1414 | |
| `getrandom` | 753 | NSS/crypto; needs CSPRNG |
| `recvmsg` | 574 (167 errors) | IPC/SCM_RIGHTS |
| `fstat` | 714 | |
| `prctl` | 645 | name, dumpable, no_new_privs, sandbox probes |
| `rt_sigprocmask` | 440 | thread signal masks |
| `fcntl` | 473 | fd flags and file locks |
| `stat` | 450 (149 errors) | |
| `sendmsg` | 417 | IPC/SCM_RIGHTS |
| `epoll_wait` | 238 | event loop |
| `epoll_ctl` | 238 | event loop |
| `rename` | 238 | profile/cache writes |
| `gettid` | 435 | threads |
| `pwrite64` | 126 | profile/SQLite |
| `statx` | 279 (9 errors) | modern stat path |
| `getdents64` | 62 | directory enumeration |
| `sigaltstack` | 200 | threads/signals |
| `clone3` | 115 | thread/process creation |
| `clone` | 11 | threads/processes |
| `execve` | 6 | child processes |
| `socket` | 31 | networking/IPC |
| `sendto` | 61 | networking |
| `recvfrom` | 201 (48 errors) | networking |
| `wait4` | 7 | child process reaping |
| `fsync` | 6 | profile durability |
| `socketpair` | 1 | IPC |
| `memfd_create` | 1 | shared memory |
| `eventfd2` | 1 | wakeups |
| `rt_sigreturn` | 1 | signal frame |
| `seccomp` | 1 (error) | sandbox probe |
| `unshare` | 1 (error) | namespace probe |

The complete unique-name list (100 syscalls, from
`firefox-headless-syscalls.txt`) is:

```
access arch_prctl bind brk clock_gettime clock_nanosleep clone clone3 close
connect dup dup2 epoll_create1 epoll_ctl epoll_wait eventfd2 execve fadvise64
fallocate fcntl fstat fstatfs fsync ftruncate futex getcwd getdents64 getegid
geteuid getgid getpeername getpid getpriority getrandom getresgid getresuid
getrusage getsockname getsockopt gettid getuid ioctl kill lseek lstat madvise
memfd_create mkdir mmap mprotect munmap newfstatat openat pipe2 poll prctl
pread64 prlimit64 pwrite64 quotactl read readlink recvfrom recvmsg rename
rmdir rseq rt_sigaction rt_sigprocmask rt_sigreturn sched_getaffinity
sched_getparam sched_getscheduler sched_yield seccomp sendmmsg sendmsg sendto
set_robust_list set_tid_address setpriority setsid setsockopt shutdown
sigaltstack socket socketpair stat statfs statx symlink sysinfo umask uname
unlink unshare wait4 waitid write writev
```

This is a **lower bound** on the ABI surface: the headless run does not open a
window, so it does not exercise the full X11/Wayland/GTK path; the numbers are
from a host with a working glibc, filesystem, D-Bus and sandbox policy.

`quotactl` errors, `statfs` failures and `unshare`/`seccomp` failures are
probes/optional features; a correct shim returns `ENOSYS`/`EPERM` and lets
the browser fall back. They are not evidence that the call can be ignored.

---

## 2. What FerrumOS has today (source evidence)

From `README.md`, `docs/ARCHITECTURE.md`, `kernel/src/*` at this commit:

| area | state |
|------|-------|
| CPU | single-core BSP only; preemptive scheduler, 128 task slots, priorities, FPU save/restore |
| ring 3 | static `ET_EXEC` ELF64 only; one `PT_LOAD` in shipped programs; 64 MiB user window at 1 TiB; image at +4 MiB; stack 64 KiB; `brk` to +16 MiB; anonymous mmap +24..+64 MiB |
| entry | `int 0x80` only; FerrumOS-native numbers 0..38; args in `rdi,rsi,rdx,r10,r8,r9`; negative errno |
| memory | 8 GiB identity map with 2 MiB pages (8 PDs); PMM bitmap 256 KiB (8 GiB cap); 4..16 MiB reserved for the Linux window; slab heap; no demand paging, no COW, no page refcounts, no ASLR, no KPTI |
| processes | `spawn` from VFS; no `fork`, no `execve`, no threads, no wait queues, no signals |
| fds | 8 fixed slots per task; console/pipe/file; no `dup`, no `fcntl`, no `O_CLOEXEC`, no epoll/eventfd/timerfd/signalfd/inotify |
| VFS | initrd compiled into kernel (~1.2 MiB, 256 nodes), writable `/tmp`; no permissions, no timestamps, no rename, no symlink, no file locks; `write_file` capped at 4 KiB. The persistent FerrumFS (`ferrumfs.rs`) and ATA PIO driver (`ata.rs`) exist and `diskfs::init()` is called, but diskfs is a separate path-based API, not the POSIX VFS; the stock Makefile disk target does not yet pass `--fs` to `mkdisk.py` |
| pipes | 16 global pipes, 4 KiB ring, polling sleeps |
| network | e1000 driver; ARP/IPv4/ICMP/UDP/DNS/TCP and a kernel HTTP helper; `SYS_SOCKET/CONNECT/SEND/RECV/RESOLVE/NETINFO` are AF_INET TCP/UDP only; no AF_UNIX, bind/listen/accept, SCM_RIGHTS, epoll or nonblocking |
| display | framebuffer console + a ring-3 desktop (`/bin/desktop`) with its own windows; no X11, no Wayland, no DRM/GPU, no EGL/GL |
| input | PS/2 keyboard/mouse; serial; no USB HID |
| storage | 128 MiB raw disk image; ATA PIO (LBA28, polled, no DMA) + FerrumFS v1 with a 16 MiB default image. FerrumFS has 4096 inodes, 4 KiB blocks, 12 direct + one indirect block per file, so **max file size ≈ 4.24 MiB** and no journal. `mkdisk.py` supports an MBR type-0x99 partition, but the Makefile target in this snapshot does not pass a FerrumFS image |
| security | SMEP/SMAP/NX/CR0.WP; no ASLR, no KPTI, no W^X for user images, no seccomp, no uid/gid, no permissions |
| random | xorshift `SYS_RANDOM`; not a CSPRNG |

The network stack is a real asset: Firefox needs IPv4/IPv6 TCP/UDP and DNS
eventually. But the socket API exposed to userland is not the Linux socket
API, and there is no IPv6, no `poll`/`epoll`, no Unix sockets, no bind/listen/
accept, and no TCP server path. It is not enough for NSS/Necko.

The 64 GiB PMM bitmap was the specific low-memory blocker for a 0x400000 ELF.
The lead applied the 8 GiB bitmap + 8 GiB `PDS` + 4..16 MiB reservation during
this run. The same checker now reports:

```
__bss_end   = 0x312000
__stack_top = 0x392000
fits below 4 MiB: True
spare below 4 MiB: 440 KiB
physical 4..16 MiB reserved: True
```

So the physical low-memory overlap is solved. The **virtual** low-window
loader (a Linux-task PML4 mapping 4..16 MiB as user pages) is still not
implemented, and `kernel/src/elf.rs` still rejects 0x400000. Keep the 4 MiB
budget as a hard invariant: the 16 GiB-only variant crossed it on consecutive
builds before the lead chose 8 GiB. See
`compat/artifacts/kernel-layout.json` and re-run
`compat/kernel_layout_check.py` after every kernel addition.

---

## 3. What is missing for Firefox

Ordered by whether it blocks *startup*, *rendering*, or only *features*.

### 3.1 Startup blockers

1. **Root filesystem and storage.** 331 MiB browser + 47.5 MiB system libs +
   fonts/certs/profile cannot fit the 128 MiB disk image or the ~1.2 MiB
   embedded initrd. An ATA PIO driver and FerrumFS now exist, which is real
   progress, but FerrumFS caps a file at ~4.24 MiB (far below libxul's
   181 MiB), has 4096 inodes, no journal, no symlinks/permissions/locks, and
   is not mounted as the POSIX VFS root. Need a larger disk image, a VFS
   integration, and a file layout that can hold 181 MiB shared libraries.
   This is a project-level blocker, not a syscall.
2. **Dynamic loader and shared libraries.** `firefox-bin` has
   `PT_INTERP=/lib64/ld-linux-x86-64.so.2`; `libxul.so` is a shared object.
   FerrumOS has no `ET_DYN`, no `PT_INTERP`, no `ld.so`, no `dlopen`, no
   file-backed `mmap`, no `mprotect`. Without these, Firefox cannot even
   reach `main`.
3. **`syscall` entry and TLS.** glibc uses `syscall`, not FerrumOS `int 0x80`;
   it needs `arch_prctl(ARCH_SET_FS)` and a per-thread FS base. FerrumOS has
   neither. This is the first thing a static glibc hello needs.
4. **General virtual memory.** The 64 MiB native window, address-ignoring
   `mmap`, no `mprotect`, no file-backed mappings, no arbitrary `munmap`, and
   `brk` capped at ~16 MiB cannot host libxul (181.6 MiB span) or `ld.so`.
5. **Processes, threads and futex.** Firefox's parent/content/GPU/socket/
   utility processes use `fork`/`execve`/`clone`/`wait4`; threads use
   `clone`/`futex`/TLS/robust lists; signal masks and handlers use
   `rt_sigaction`/`rt_sigprocmask`/`rt_sigreturn`/`sigaltstack`. FerrumOS has
   `spawn` and a single task model, no fork, no exec, no threads, no signals.
6. **Unix sockets and fd passing.** Firefox IPC uses `socketpair(AF_UNIX)`,
   `sendmsg`/`recvmsg` with `SCM_RIGHTS`, `epoll`/`poll`, `eventfd`/`timerfd`,
   `memfd_create`. FerrumOS has only AF_INET TCP/UDP and no epoll/eventfd.
7. **Display server.** GTK3 needs X11 or Wayland. FerrumOS has a framebuffer
   and a custom desktop but no X11 server and no Wayland compositor.
   Headless mode is a valid intermediate milestone but not a browser UI.
8. **Writable profile and filesystem semantics.** Firefox writes
   `~/.mozilla/firefox/...` (SQLite `cert9.db`, `key4.db`, `places.sqlite`,
   cache, locks) and uses `rename`, `symlink`, `fcntl` locks, `fsync`,
   `ftruncate`, `getdents64`, `statx`, `mkdir`/`rmdir`/`unlink`, and
   `memfd`/shm. The VFS has no rename/symlink/locks/permissions and
   `write_file` is 4 KiB per call. No persistence.
9. **Fonts, certificates, NSS, D-Bus.** fontconfig/freetype need font files
   and a cache; NSS needs `/dev/urandom` or `getrandom` and a writable DB;
   GTK/GIO want a D-Bus session bus; Firefox's desktop integration expects
   portals/notifications. None of this exists.

### 3.2 Rendering/feature blockers

10. **GPU/DRM/EGL/GL.** No DRM driver, PCI GPU, EGL/GL, or llvmpipe. Use
    software Cairo/WebRender; expect CPU cost. llvmpipe needs LLVM/JIT and
    `mmap`/`mprotect`, not a shortcut.
11. **Audio.** `libasound` is linked; can be disabled/null for a demo.
12. **Sandbox/seccomp/namespaces.** Firefox's content sandbox uses
    `seccomp`/`prctl`/`unshare`; the host run shows `unshare` failing with
    `EPERM` and `seccomp` failing once, yet `--version` and headless still
    work. A demo can disable the sandbox, but that is a security regression
    and not the default browser.
13. **Security fundamentals.** `getrandom` is a xorshift, not a CSPRNG; no
    ASLR, no KPTI, no user W^X. These do not block startup but make running a
    network browser dishonest as a "secure" result.
14. **SMP.** Firefox uses threads; a single-core kernel can run them, but
    performance and some race assumptions differ. The scheduler is not
    SMP-safe; this is a performance/robustness limitation, not a hard startup
    blocker.
15. **USB/input.** PS/2 only; a laptop with a USB keyboard/mouse has no
    input in FerrumOS. The target machine matters.

### 3.3 What is *not* a blocker (or is smaller than it looks)

* **The 0x400000 physical conflict** is solved: the 8 GiB bitmap + 8 GiB PDS
  + 4..16 MiB reservation are applied and `__stack_top` is below 4 MiB. The
  **virtual** Linux-task PML4 is still missing (see the loader plan). The
  browser itself is PIE and will live high, so this only affects the fixture
  and ordinary `ET_EXEC` binaries.
* **A vDSO** is optional initially. `AT_SYSINFO_EHDR=0` and syscall fallbacks
  are valid; a broken vDSO is worse than none.
* **Static glibc** avoids `ld.so` for the first ABI milestone; it is a good
  stepping stone, not a Firefox solution.
* **A remote X server** would make a window appear, but it is not native
  FerrumOS graphics and does not satisfy the goal; it is not proposed as the
  end state.

---

## 4. Staged plan with gates

No stage below S0 exists today. Each gate is a test that must pass **on
FerrumOS**, not on the host; host checks are only preparation.

### S0 — Foundation (this deliverable)

* `kernel/src/linux_abi/` compiles no_std; host tests pass; the lead added
  `mod linux_abi;` and the real kernel build accepts it.
* 379-number table, 137 validated specs, ELF validation (including real
  `firefox-bin`/`libxul.so` headers), auxv/stack builder, low-window PML4
  plan, fd/signal/proc models.
* Low-memory plan applied: 8 GiB bitmap + 8 GiB PDS + 4..16 MiB reservation;
  current kernel fits below 4 MiB with 440 KiB spare.
* Static Linux fixture at 0x400000 is valid and host-executed.
* **No Linux task exists on FerrumOS; the fixture has not run there.** Gate:
  `compat/run-all.sh` green; the lead proceeds to S1.

### S1 — Boot the static fixture on FerrumOS (no libc)

Requires: 8 GiB (or 16 GiB + PDS) bitmap, 4..16 MiB reservation, Linux PML4,
`syscall` entry?
Actually a no-libc fixture can use the FerrumOS `int 0x80` if rewritten, but
to prove the Linux path it should use `syscall`. Gate:

* kernel maps 0x400000, builds auxv, enters ring 3 with `%rsp` at argc;
* fixture's `write(1, ...)` and `exit(0)` syscalls work;
* serial output and exit status 0;
* no kernel faults with a Linux CR3; timer interrupts still work.

### S2 — Static glibc hello

Requires: `arch_prctl`, `set_tid_address`, `set_robust_list`, `rseq` ENOSYS,
`brk`, `mmap`, `mprotect`, `openat/read/write/close`, `uname`, `getrandom`,
`clock_gettime`, fatal signals. Gate: a `-static` glibc program prints and
exits 0; `ldd` says "not a dynamic executable".

### S3 — Static pthreads

Requires: `clone`, futex wait/wake/bitset, per-thread FS base, robust list,
signal masks/frames, `mprotect`. Gate: 4 threads increment a shared counter,
join, and exit 0. This is the real test of TLS and futex.

### S4 — Dynamic glibc hello

Requires: file-backed `mmap`, `ld.so`, shared libc, `AT_BASE`/`AT_PHDR`/
`AT_ENTRY`, `mprotect`/RELRO, `dlopen(libm)`, `munmap`, `madvise`/`mremap`.
Gate: dynamic hello exits 0; a `dlopen` test resolves a symbol.

### S5 — Writable rootfs and profile

Requires: larger disk/ramdisk, block driver/filesystem or robust ramfs,
`rename`, `symlink`, `fcntl` locks, `fsync`, `ftruncate`, `getdents64`,
`statx`, `memfd`/shm, permissions. Gate: SQLite creates/reads a DB; a fake
Firefox profile directory can be created and locked.

### S6 — IPC/event loop

Requires: AF_UNIX, `socketpair`, `sendmsg`/`recvmsg` + `SCM_RIGHTS`, `epoll`,
`eventfd`, `timerfd`, `signalfd`, `pipe2`, `poll`. Gate: a GLib main-loop
test, a socketpair fd-passing test, and an epoll timeout test.

### S7 — Display

Requires: X11 server (Xvfb/kdrive/Xfbdev port) or Wayland compositor; libX11/
libxcb or libwayland; software Cairo/pixman; input from PS/2/framebuffer;
shared memory. Gate: a minimal X11 client (`xeyes`/`xclock`) or GTK3 demo
window renders on the FerrumOS framebuffer and receives input.

### S8 — GTK3 / Firefox headless

Requires: S1–S7, GTK3 stack, fontconfig/fonts, NSS, profile, D-Bus (or a
documented reduced environment), `getrandom` CSPRNG, `statx`, `seccomp`
probe fallbacks. Gate: `firefox --headless --screenshot about:blank` writes
a PNG on FerrumOS, with sandbox/GPU/audio disabled and a documented
environment.

### S9 — Firefox windowed

Requires: display path from S7, fonts, D-Bus, profile, IPC, multiprocess,
no GPU by default. Gate: a local `about:blank`/HTML page renders in a window
on FerrumOS; basic navigation works. Then enable sandbox/GPU/audio one at a
time.

### S10 — Zen

Zen is a Firefox fork with the same Gecko runtime and a similar dependency
closure. Gate: the same stages with Zen's tarball; no new kernel subsystem is
expected, but launcher/profile/update differences need testing.

Do not skip S2–S4 and jump to Firefox. The browser assumes a working dynamic
loader, threads, signals and file-backed VM; debugging those through libxul
is much harder than through a 10-line glibc test.

---

## 5. Dependencies and environment for a first Firefox headless milestone

Even headless Firefox needs:

```
glibc + ld.so                       (dynamic loader, NSS, pthreads)
libstdc++ / libgcc_s                (Firefox C++)
GTK3/GDK3/GLib/GIO/GObject          (libxul links them even headless)
Pango/Cairo/gdk-pixbuf/fontconfig   (text and images)
freetype, harfbuzz, pixman, png...  (font/image backends)
NSS/NSPR, libmozsqlite3             (bundled)
dbus-1 (libdbus), xkbcommon         (linked)
libX11/XCB or Wayland client        (linked; headless may not connect)
fonts (DejaVu/Liberation/Noto)      (fontconfig)
/etc/ssl/certs, NSS DB              (TLS roots/profile)
writable $HOME, /tmp, /dev/shm      (profile, SQLite, shared memory)
/dev/urandom or getrandom           (NSS)
```

Set a reduced environment for a first run:

```
MOZ_HEADLESS=1
MOZ_DISABLE_GPU_PROCESS=1
MOZ_DISABLE_CONTENT_SANDBOX=1       # security regression; document it
MOZ_DISABLE_GPU_SANDBOX=1
LIBGL_ALWAYS_SOFTWARE=1
GSK_RENDERER=cairo
NO_AT_BRIDGE=1
LANG=C.UTF-8
HOME=/tmp/home
XDG_RUNTIME_DIR=/tmp/run
FONTCONFIG_FILE=/etc/fonts/fonts.conf
```

These are host-side knobs from the Linux build, not a claim that they work on
FerrumOS. The sandbox flags are a demo concession; a real browser must not
ship with them.

---

## 6. Estimate and risk

This is not a one-patch feature. The dependency chain is:

```
low memory / PML4
  -> syscall entry + TLS
    -> static glibc
      -> threads/futex/signals
        -> dynamic loader + file-backed VM
          -> rootfs + profile semantics
            -> AF_UNIX IPC + event loop
              -> X11/Wayland + GTK
                -> Firefox headless
                  -> Firefox windowed
                    -> Zen
```

The kernel work (S1–S4) is large but well-bounded by the ABI table and tests
here. The rootfs/display work (S5–S8) is larger: a 331 MiB browser plus a
display server and a writable profile is a distribution-sized payload. The
ATA/FerrumFS work in this tree is a start, but a 4.24 MiB maximum file and a
128 MiB image are not a browser rootfs. There is no honest schedule estimate
in this document; the gate list is the plan, not a promise.

The technical feasibility is real: a Linux userspace ABI on a non-Linux
kernel is a known design (WSL1, Linuxulator-style layers), and Firefox is an
ordinary dynamically linked Linux program once the ABI is complete. The
engineering distance is the issue, not a fundamental impossibility.

What would make the goal unreasonable:

* insisting on the current 128 MiB image / embedded initrd;
* insisting on the current 64 MiB user window;
* requiring Firefox's full sandbox and GPU stack before a first run;
* expecting a browser to run without a display server and calling a remote X
  server "native";
* using a VM or emulator, which is explicitly forbidden and would not be
  FerrumOS running Firefox.

---

## 7. Non-claims

* Firefox has **not** run on FerrumOS.
* Zen has **not** run on FerrumOS.
* The fixture has run on the host Linux kernel only.
* The host `firefox --version`/headless screenshot is evidence about the
  browser build on Linux, not about FerrumOS.
* The syscall counts are from one host run and will differ with version,
  configuration, display backend and sandbox policy.
* The 90-library closure is Ubuntu 24.04 + Mozilla's bundled libraries; a
  different distro/rootfs will produce a different set, but not a smaller
  fundamental ABI.

The next honest milestone is S1: the 0x400000 fixture printing and exiting 0
on a booted FerrumOS. Until that transcript exists, the compatibility layer is
a tested foundation, not a working Linux environment.
