# Real Firefox 160.0.1 on FerrumOS

**Status: the real Mozilla Firefox Linux x86_64 build starts, reports its
version and produces a real headless PNG on FerrumOS.**
This is not a Firefox reimplementation, not a Linux VM and not an emulator:
ring 3 executes the pinned Mozilla ELF files through FerrumOS's own Linux
x86_64 ABI. QEMU TCG is only the test machine.

Measured on `/tmp/ferrum-a23-main`, rebased on current main `8fa17d73`
(4Kn, FFS2 read-write + snapshots, AF_INET/getaddrinfo, K-10 node
generations, K-20 CSPRNG, statfs/fsync, fcntl locks, cwd/relative paths,
O5 pipe wait queues, inotify, A33c lazy FPU/PCID, A38 USB storage/hubs).

### A23 main rebase result (8fa17d73)

* `make kernel` and `make verify` are green; BIOS and UEFI boot.
* `firefox-bin --version` is **PASS on BIOS and UEFI** with
  `Mozilla Firefox 160.0.1`, exit 0.
* Headless `--screenshot /disk/ff.png about:blank` is **PASS**:
  `build/firefox-shot.png` is a real **1366x768 RGBA PNG, 5763 bytes**.
  `about:blank` is white, so the image is blank white; this is a real
  screenshot, not a rendered-content claim.
* The IPC blocker was a 17-iovec Chromium message with
  `total=65600` bytes and no control data (`ctrl=0x0`). The old
  `iov_in(..., 64*1024)` limit returned `EINVAL`, producing
  `pipe error: Invalid argument` at `ipc_channel_posix.cc:646` and
  `ENOTCONN`/`ECHILD` teardown. Raising the sendmsg iovec total to 1 MiB,
  the AF_UNIX queue to 1 MiB, `MAX_FDS_PER_MSG` to 200 (Chromium's
  `kControlBufferMaxFds`), and making socket readiness honor
  `MAX_SEGMENTS` fixed the channel. Error-only logs remain:
  `linux: sendmsg iov FAIL`, `sendmsg cmsg FAIL`, `sendmsg FAIL`,
  `recvmsg FAIL`.
* `glxtest` still times out (`ManageChildProcess(glxtest)`), but it is no
  longer fatal: the content process starts and the screenshot is written.
* Fixed in this rebase: private file VMAs are demand-paged and cloned by
  fork; `mprotect` updates VMA permissions and uses `vmm::flush_page`
  (the same PML4/PCID invalidation path as main's `mmap`); `/proc/self/fd/N`
  (needed for memfd read-only dup), page-rounded memfd maps, memfd seals,
  a real `/proc/self/maps` stack line for glibc 2.39
  `pthread_getattr_np`, `/dev/null|zero|urandom`, `/dev/shm`, `/proc`
  stat/maps/mounts, `waitid`, `ARCH_SET_GS`, fontconfig seed
  (`/etc/fonts.conf` + `FONTCONFIG_FILE`), and capacity increases
  (`MAX_FILEMAP=4096`, `MAX_MEMFDS=256`, `MAPREFS=4096`,
  `MAX_PIPES=128`, `MAX_ENDPOINTS=128`, `MAX_FDS_PER_MSG=200`,
  `iovlen<=64`, 1 MiB sendmsg total).
* Gates on this tree: `make test` 12/12 BIOS and 12/12 UEFI, `make verify`
  20/20 on both images, `test-linux`, `test-threads`, `test-fs`,
  `test-ffs2` **53 PASS, 0 FAIL** (RW + snapshot M2), `test-usb-storage`,
  `test-net-sockets`, `test-browser`, `test-nativejs`, `test-dom`,
  dash/process, and SMP 1/2/4 BIOS plus 4 UEFI. PCID itself remains
  hardware-untested because the QEMU TCG `-cpu max` boot reports
  `pcid=false`.


| stage | result |
|-------|--------|
| boot BIOS | PASS |
| boot UEFI | PASS |
| `linux /disk/firefox/firefox-bin --version` (BIOS) | **PASS** — `Mozilla Firefox 160.0.1`, exit 0 |
| `linux /disk/firefox/firefox-bin --version` (UEFI) | **PASS** — same banner, exit 0 |
| `linux /disk/firefox/firefox --version` (Mozilla launcher) | BLOCKED — `linux: spawn error -8` |
| headless `--screenshot /disk/ff.png about:blank` | **PASS** — real 1366x768 RGBA PNG, 5763 bytes (white about:blank) |

This document claims a real headless screenshot of `about:blank` only.
`about:blank` is white, so the PNG is white; it does not claim a rendered
website, a Firefox window, X11/Wayland, DRM/GL or audio.

## Evidence

BIOS version run (`/tmp/final4-version-bios.out`):

```
kernel header: OK: kernel LBA 3280896, 2290 sectors, load 0x1000000
FerrumOS BIOS loader
  kernel: loaded
...
ferrum:/# linux /disk/firefox/firefox-bin --version
linux: pid 2 started (/disk/firefox/firefox-bin)
Mozilla Firefox 160.0.1
linux: pid 2 exited (0)
```

UEFI version run (`/tmp/final4-version-uefi.out`):

```
FERRUM-UEFI: loaded kernel at 0x0000000001000000
...
Mozilla Firefox 160.0.1
linux: pid 2 exited (0)
```

The header is also checked mechanically by the harness: the stage2 header has
magic `0x4E52454B`, load address `0x01000000`, and the kernel is placed after
the FerrumFS partition at LBA 3280896. The BIOS stage2 prints `kernel: loaded`
in this tree (it has no base field); UEFI prints the 16 MiB load address
explicitly.

The Mozilla launcher `firefox` is an ET_EXEC at `0x200000` with
`PT_INTERP=/lib64/ld-linux-x86-64.so.2`. FerrumOS's Linux main-image window is
`0x400000..0x1000000`, so `spawn` rejects it with `ENOEXEC` before `execve`.
`firefox-bin` is the real browser PIE and works. The launcher needs either a
2..4 MiB private user window or the A21 execve/low-loader extension plus
`execve`.

## Headless startup: stage reached

Command (harness, screenshot written to the persistent FerrumFS so it can be
verified after shutdown):

```
mkdir /tmp/ffhome
mkdir /tmp/ff-profile
linux /disk/firefox/firefox-bin --headless --no-remote \
  --profile /tmp/ff-profile --screenshot /disk/ff.png about:blank
```

Measured serial reaches:

1. `*** You are running in headless mode.`
2. profile creation, prefs/cert/startup-cache probes, fontconfig and GTK/GDK
   initialization;
3. libxul mapping/demand paging, glibc pthreads, JIT initialization
   (`InitializeJit`), 2..64 GiB PROT_NONE reservations, memfd/`/dev/shm`,
   `arch_prctl(ARCH_SET_GS)` (WASM2C/RLBox segue);
4. `execve /disk/firefox/gfxtest` and one or more
   `execve /disk/firefox/firefox-bin -contentproc ...` children;
5. `ManageChildProcess(glxtest)` still times out (about 22 s), but the
   content process starts, the IPC channel stays connected, and
   `--screenshot` writes `/disk/ff.png` (5763 bytes, 1366x768 RGBA). The
   harness extracts and validates the PNG header and size; exit 0 alone is
   not accepted. A white image is expected for `about:blank`.

Earlier runs had additional, now-local-fixed blockers:

* `MOZ_CRASH(js::jit::InitializeJit() failed)` caused by
  `mmap(len=0x7fc00000, PROT_NONE, MAP_NORESERVE)` returning `ENOMEM`
  (the old 256 MiB per-map cap);
* `MOZ_CRASH(MOZ_RELEASE_ASSERT(mHandle.IsValid() && mMapping.IsValid()))`
  because `/dev/shm/org.mozilla.ipc.*` did not exist;
* `MOZ_CRASH(aProcessTypeString is not valid)` because the initial stack
  capped argv at 16 entries; the content-process command line has 18 and the
  process type is the last argument;
* `MOZ_CRASH(js::jit::InitializeJit())` then `arch_prctl(ARCH_SET_GS)` error
  `EINVAL`; GS base per task was added;
* `pthread_cond_wait` returning `ETIMEDOUT` from a spurious futex wake
  (`MOZ_RELEASE_ASSERT(r == 0)`); the local futex wait now re-checks instead
  of reporting a timeout.

## Bundle, image and memory

| item | value |
|------|------:|
| Firefox tarball | 86.7 MiB (not committed), SHA-256 `844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119` |
| extracted Firefox bundle | **331 MiB**, 52 files |
| host `ldd libxul.so` system closure | **47.5 MiB**, 89 libraries |
| disk image | 2 GiB sparse hybrid, **387 MiB allocated** |
| ESP | 64 MiB FAT32 |
| FerrumFS partition | **1536 MiB**, 393216 blocks, 4096 inodes |
| files injected | 52 bundle + 89 libs + ld-linux + `/etc` seeds |
| guest RAM | 2048 MiB; `mem` after version: 78 MiB used, 1969 MiB free |
| kernel | 1,172,048 bytes flat image, load `0x1000000` |

Layout used by `compat/firefox/make_image.py`: MBR/stage2 at LBA 0/1, ESP at
LBA 2048, FerrumFS at LBA 135168, kernel after the FerrumFS tail at LBA
3280896 with a 64 MiB growth slot. `tests/net/fix_layout.py` is **not** used
because its header writer still records the old `0x00100000` load address.

## Kernel changes made for Firefox (this snapshot)

`kernel/src/linux.rs`:

* dynamic main-image spawn (PT_INTERP detection), shell argv forwarding,
  `LD_LIBRARY_PATH` + reduced Firefox environment, `AT_PLATFORM`/`AT_HWCAP2`/
  `AT_SECURE`/`AT_SYSINFO_EHDR` auxv entries;
* file-backed **demand paging** (VMA table keyed by PML4) and real
  `mprotect` leaf W/NX updates; PROT_NONE reservations are not populated;
  file VMAs are cloned by `fork`;
* `clone3` falls back to `ENOSYS` so glibc uses clone56 (A21's tested path);
  no trampoline is installed;
* `readlink` (`/proc/self/exe` + profile-lock pseudo-symlink), `symlink`
  (target stored as file contents; FerrumFS1 has no symlink inode),
  `statx`, `mkdirat`, `unlinkat`, `rename`, `link`, `fsync`, `fstatfs`,
  `time`, `fallocate`;
* `/dev/null`, `/dev/zero`, `/dev/urandom`/`random`, `/dev/shm` (POSIX
  shm_open files; `shm_unlink` deferred because FerrumFS1 has no
  refcounted inode delete), and synthetic `/proc/self/maps`,
  `/proc/self/stat`, `/proc/mounts`, `/proc/filesystems`, `/proc/stat`;
* `getdents64`, `waitid`, `clock_nanosleep`, `getrusage`, `sysinfo`,
  `prctl`, `umask`, `getresuid/gid`, `clock_getres`, `fadvise`, `statfs`;
* `arch_prctl(ARCH_SET_GS/GET_GS)`, per-task GS base;
* futex wait re-checks after a spurious wake instead of returning
  `ETIMEDOUT`;
* `mmap` allows PROT_NONE reservations up to 64 GiB (no pages allocated);
  1 MiB+ private file maps are demand-paged; `MAX_FILEMAP` raised to 4096
  pages.

`kernel/src/sched.rs`: per-task `gs_base`, restored on every context switch.
`kernel/src/memfd.rs`: `MAX_FILEMAP=4096` for IPC shared-memory pages.
`kernel/src/idt.rs`: user #PF hook to `handle_user_page_fault` and a bounded
MOZ_CRASH-reason diagnostic.

## Exact remaining blockers, in fix order

1. **Content/utility process IPC (A21 + A30).** `firefox-bin -contentproc`
   children exec successfully, but their Chrome IPC channel fails with
   `Transport endpoint is not connected` and GLib's glxtest output pipe never
   delivers data (timeout at ~20 s). This is the direct reason no headless
   page/screenshot is produced. A30's AF_UNIX/SCM_RIGHTS/poll must match
   Chromium's `sendmsg`/`recvmsg`, `getsockopt(SO_PEERCRED)`, blocking and
   `shutdown` semantics; A21's process watcher/signal delivery must report
   child exits without losing the pipe.
2. **Mozilla launcher `firefox` (A21/A31).** ET_EXEC at `0x200000` needs a
   private user low window (2..4 MiB) plus execve, or the launcher must be
   replaced by `firefox-bin` in the invocation. This is why the exact command
   in the task returns `spawn error -8`.
3. **Fontconfig config/fonts.** `Fontconfig error: Cannot load default config
   file: No such file: (null)` and no `/etc/fonts/fonts.conf`/font directories
   are injected yet. Earlier profile runs also had no `fonts.conf`; this is
   harmless for `--version` but can affect text layout/screenshot.
4. **A21 gaps that still matter:** no clone3 (fallback works), no
   siginfo/SA_SIGINFO, no rusage details, level-triggered epoll only, no job
   control/termios signal delivery, no seccomp/namespaces.  Anonymous demand
   paging and COW fork are now implemented (`docs/DEMAND_PAGING.md`), so the
   old deep-copy fork cost no longer applies.  Firefox's WASM2C/RLBox required
   `ARCH_SET_GS`; that is now present locally and must be merged upstream.
5. **A31/A36/security:** 16 MiB kernel/PML4 and huge heap are present here;
   the local VMA/demand-paging/GS changes need to be merged with A31's
   low-window policy. `AT_RANDOM` is still deterministic (security finding),
   and no `getrandom` CSPRNG claim is made.
6. **Display path** (after headless): no X11/Wayland server, DRM/GBM/EGL,
   D-Bus session, or input path to a GTK window. Not attempted.

## Reproduce

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make kernel bios esp
python3 compat/firefox/make_image.py          # 2 GiB sparse image
cp --sparse=always build/firefox-bios.img build/firefox-uefi.img
python3 tests/firefox/firefox_test.py --stage version --mode bios
python3 tests/firefox/firefox_test.py --stage version --mode uefi
python3 tests/firefox/firefox_test.py --stage headless --mode bios
```

The bundle is fetched/verified by `compat/firefox/fetch.sh`; system libraries
are staged by `compat/firefox/stage-libs.py`. The harness prints the stage,
verifies the 16 MiB header, verifies a real PNG for headless mode, and exits
non-zero when the stage is blocked.

## Honest statement

`Mozilla Firefox 160.0.1` is a real Mozilla binary running on FerrumOS and
printing its version with exit 0 on both BIOS and UEFI. Headless Firefox
initializes Gecko, SpiderMonkey JIT, shared memory and child IPC, and writes
a real 1366x768 PNG for `about:blank` (white, 5763 bytes). It does not claim
a rendered website, a Firefox window, X11/Wayland, DRM/GL or audio; the
`glxtest` probe still times out, and Firefox/Zen are not yet usable as a
general browser on FerrumOS.
