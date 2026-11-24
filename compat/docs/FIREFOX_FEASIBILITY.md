# Firefox / Zen on FerrumOS: measured feasibility and blockers

**Bottom line: A23 proved that the real Mozilla Firefox 160.0.1 Linux x86_64
binary can execute on FerrumOS through the native Linux ABI and produce a real
headless PNG. On current main `1f20415e`, `--version` passes on BIOS with a
virtio-blk/FFS2 disk (ATA/FFS1 is storage-dependent and can stall), while
headless startup blocks after GTK in a polled block completion (ATA or virtio);
no current screenshot or NSS DB is produced. Firefox is not a supported browser on
FerrumOS, no current website/render is claimed, Zen has not been tested, and
the native desktop/compositor is not Firefox/GTK parity.**

**Historical note:** references to `ATA/FFS1` describe runs on the retired
FerrumFS1 image format.  FerrumFS1 has been removed; every current image and
test uses FFS2.  The measurements are preserved as dated evidence.

This document is evidence, not a plan. It separates:

1. **Measured on FerrumOS** under QEMU (the browser ELF bytes execute in ring 3
   through FerrumOS's own `syscall` entry, `ld.so`, file-backed VM and
   process/thread layer).
2. **Measured on the host Linux kernel** about the pinned Mozilla bundle
   (`ldd`, `readelf`, NSS/profile files). The host is only a test bench.
3. **Not implemented / not claimed**, with the smallest next blocker where it
   is known.

The old A23-era claim that "no browser process has executed on FerrumOS" is
obsolete. Its kernel, IPC and headless-PNG changes are in current main; the
current re-run evidence is linked from `docs/FIREFOX.md`.

## 1. Pinned bundle and library closure

| item | value |
|------|------:|
| Firefox | 160.0.1, Linux x86_64, en-US |
| tarball | `firefox-160.0.1.tar.xz`, 90,943,956 bytes (86.7 MiB) |
| tarball SHA-256 | `844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119` |
| extracted bundle | 345,977,131 bytes (329.9 MiB), 51 files |
| `libxul.so` | 189,717,568 bytes |
| host `ldd libxul.so` closure | 89 libraries, 49,807,088 bytes (47.5 MiB) |
| interpreter | Ubuntu 24.04 `ld-linux-x86-64.so.2`, 236,616 bytes, SHA-256 `5fc0940888e9d2e1a00e66d6b1a559c36364ee867683652e1074fa576952cc3f` |

The 87 MiB tarball and 331 MiB bundle are **not committed**. They are cached
under `compat/firefox/cache/` (git-ignored), fetched by
`compat/firefox/fetch.sh` with a pinned SHA-256, and closed over by
`compat/firefox/stage-libs.py`.

`stage-libs.py` writes `compat/firefox/stage/manifest.json` with the bundle
file count/bytes and every closure library's SONAME, host path, size and
SHA-256. A path-free record of the same host closure is committed as
`compat/firefox/closure-ubuntu2404-160.0.1.json`; it is host evidence, not a
FerrumOS ABI guarantee. Regenerate both if the host glibc/GTK stack changes.

The bundle contains its own NSS/NSPR, SQLite, Gecko codecs and
`libmozsandbox.so`. Everything else in the table above comes from the host
closure: glibc, libstdc++, GTK3/GDK3/GLib/GIO, Pango/Cairo/harfbuzz/pixman,
freetype/fontconfig, X11/XCB, Wayland client, D-Bus/systemd, zlib and friends.

## 2. What FerrumOS itself provides now

These are executable facts from the current tree, not a redesign:

* 16 MiB physical kernel load, 64 MiB image bound, 0..8 GiB identity map with
  8..64 GiB fallback; Linux task PML4 with the 4..16 MiB low image window and a
  large high arena.
* `syscall`/`sysret` Linux entry, per-task `fs_base`/`gs_base`, glibc 2.39
  startup, pthreads, futex, TLS, signals, `clone`/`clone3` fallback,
  `fork`/`vfork`/`execve`/`wait4`, demand-paged anonymous and private
  file VMAs, COW fork and `mprotect`.
* Dynamic-linked Linux main images through the in-tree `ld.so`, including
  Firefox `libxul.so`'s 181.6 MiB span and libxul's 49 direct `DT_NEEDED`
  entries.
* AF_UNIX `socketpair`, `SCM_RIGHTS`, `memfd_create`, `MAP_SHARED`, blocking
  and polled I/O, `eventfd`/`timerfd`/`signalfd`, epoll, pipes and PTYs.
* A writable `/disk` (FFS2), `/tmp` heap VFS, `/dev/shm`,
  `/proc/self/{maps,stat,fd}`, `/dev/urandom`,
  `getrandom`, `rename`, `unlink`, `mkdir`, `fsync`, `ftruncate`, `statx`,
  `getdents64`, `fcntl` locks and POSIX credentials.
* A native Wayland compositor/desktop and a native D-Bus M1 broker. Neither is
  a GTK/X11 session, and neither is claimed to host Firefox.

The kernel's Firefox environment is a test fixture in `kernel/src/linux.rs`:
`LD_LIBRARY_PATH=/disk/firefox:/disk/lib:/disk/lib64`,
`HOME=/tmp`, `XDG_RUNTIME_DIR=/tmp`, `MOZ_HEADLESS=1`,
`MOZ_DISABLE_CONTENT_SANDBOX=1`, `MOZ_DISABLE_GPU_SANDBOX=1`,
`MOZ_DISABLE_GPU_PROCESS=1`, `MOZ_CRASHREPORTER_DISABLE=1`,
`MOZ_FORCE_DISABLE_E10S=1`, `LANG=C.UTF-8` and
`FONTCONFIG_FILE=/disk/etc/fonts.conf`. These sandbox switches are a documented
security regression, not a supported browser configuration.

## 3. Current measured run

**Result (2026-11-23, main `1f20415e`): version PASS on BIOS with
virtio-blk+FFS2; the default ATA+FFS1 path is storage-dependent and can stall;
headless reaches GTK/content processes but produces no current PNG.**

`linux /disk/firefox/firefox-bin --version` prints `Mozilla Firefox 160.0.1`
and `linux: pid 2 exited (0)` on BIOS with a virtio-blk + FerrumFS2 data disk:
boot says `virtio-blk: vd0 ... probe=ok` and `disk: FerrumFS2 mounted at
/disk`. The same version proof passed on `c00ffc7d` with ATA+FFS1 on BIOS and
UEFI. On final `1f20415e`, ATA+FFS1 version stalls in `ata::Ata::wait_drq`
(BIOS) or `ata::read_sectors` (`kernel/src/ata.rs:310`, UEFI), status `0xd0`;
UEFI+virtio hits a kernel #PF in the virtio high BAR
(`cr2=0xffffc60000400014`). The Firefox code is identical; the blocker is the
kernel storage stack.

Headless `--screenshot /disk/ff-blank.png about:blank` reaches:

```
*** You are running in headless mode.
[2, Main Thread] WARNING: Locale not supported by C library.
(firefox:2): Gtk-WARNING: Locale not supported by C library.
[GFX1-]: FireTestProcess failed: Failed to spawn child process
        /disk/firefox/gfxtest (Operation not supported)
linux: build_stack enter argc=18 envc=29 ...
```

then blocks in a polled block completion. ATA+FFS1: CPL=0, RIP
`0x01044daa`/`0x01045ca0`, ATA status `0x1f7` = `0xd0`; `addr2line` maps to
`ata::Ata::wait_drq` (`kernel/src/ata.rs:479/488`) inlined in
`Ata::read_sectors` (`:306`). IDE trace last command is a single-sector read
at LBA 909240; FFS2 block 96759 is `/lib/libxkbcommon.so.0` offset 114688.
virtio+FFS2: RIP `0x01050f2b`, `virtio::Transport::wait_used`
(`kernel/src/virtio.rs:668`), even with /tmp profile and with/without
`-snapshot`. AHCI: `ahci::Port::issue` (`kernel/src/ahci.rs:279`).

The same run's `gfxtest` spawn failure (`EOPNOTSUPP`) is a separate Linux ABI
gap, likely `clone3(CLONE_PIDFD)` returning EOPNOTSUPP instead of ENOSYS.
No `ff-blank.png`, page render or `linux: pid 2 exited` is produced.

The profile is read/written (`prefs.js` 2,946 bytes, `compatibility.ini` 157,
`extensions.json` 6,971, zero-byte `cookies.sqlite`, lock/startup-incomplete
markers), but **no NSS DB** exists; nothing is faked. A23's historical
1366x768/5763-byte PNG is not this run.

The harness builds one disposable hybrid image (default 2 GiB: 64 MiB FAT32
ESP plus 1.5 GiB FFS2; a 1 GiB/768 MiB reduced image is also supported),
injects the bundle, flat host closure, text-only profile and local test page,
then boots BIOS and UEFI sequentially from fresh sparse copies.

Commands:

```sh
compat/firefox/fetch.sh
python3 compat/firefox/stage-libs.py
python3 compat/firefox/stage-profile.py
make test-firefox
```

Exact artifacts: `build/firefox-bios.log`, `build/firefox-uefi.log`,
`build/firefox-bios-version-registers.txt`,
`build/firefox-bios-blank-registers.txt`, `build/firefox-report.json`,
`build/firefox-errors.log`, `tests/firefox/evidence-2026-11-23.txt`.
`make test` is 36/36 BIOS and 36/36 UEFI, `make test-linux` PASS, `make verify`
21/21 checks on both images.
## 4. Writable profile and NSS

The profile is ordinary Firefox text state, not a fake certificate store:

```
/disk/firefox-profile/profiles.ini
/disk/firefox-profile/default/prefs.js
/disk/firefox-profile/default/user.js
/disk/firefox-profile/default/{cache2,startupCache,storage,...}/.keep
```

The browser is invoked with `--profile /disk/firefox-profile/default`, so it
does not depend on the kernel's fixed `HOME=/tmp`. The harness lists the
profile after Firefox exits and extracts `prefs.js`, `cert9.db`, `key4.db`,
`pkcs11.txt`, `times.json` and `compatibility.ini` from the stopped QEMU image.
It records size, SHA-256 and whether the first bytes are `SQLite format 3\0`.
It never seeds or fabricates a certificate, key or trust entry.

Measured NSS result for this run:

**Not initialized.** Firefox wrote normal profile state (`prefs.js`,
`compatibility.ini`, `extensions.json`, zero-byte `cookies.sqlite`,
lock/startup-incomplete markers) but no `cert9.db`, `key4.db` or `pkcs11.txt`
exists. The browser stopped in ATA PIO before NSS softokn initialized its DB;
nothing was faked. This is not a verdict that NSS softokn is broken, and it is
not an HTTPS/trust pass.
A failure here is a real NSS/FFS2 blocker even if `--version` and a blank
screenshot work: `--version` does not prove a usable trust database, and an
empty DB would not make HTTPS work. See `docs/FIREFOX_PROFILE.md`.

## 5. Startup stages and exact blockers

**Current re-run (main `1f20415e`; version PASS is BIOS+virtio+FFS2):**

0. BIOS and UEFI boot; shell prompt.
1. `firefox-bin --version`: dynamic loader, libxul and glibc startup; prints
   `Mozilla Firefox 160.0.1` and exits 0 on BIOS with virtio+FFS2 (and on
   c00ffc7d ATA+FFS1 BIOS/UEFI). On final 1f20415e the ATA+FFS1 version path
   stalls in `ata::wait_drq`; UEFI+virtio hits a virtio BAR #PF.
2. Headless `about:blank`: `*** You are running in headless mode.`, GLib/GTK
   locale warning, `gfxtest` child `EOPNOTSUPP`, two 18-argv child stacks.
3. The profile gets `prefs.js` (2,946 B), `compatibility.ini` (157 B),
   `extensions.json` (6,971 B), zero-byte `cookies.sqlite` and startup lock
   markers. No `cert9.db`/`key4.db`/`pkcs11.txt`.
4. The kernel then stalls in a polled block completion: ATA `wait_drq` on a
   traced single-sector read (LBA 909240; FFS2 block 96759 =
   `/lib/libxkbcommon.so.0` offset 114688) or virtio
   `Transport::wait_used` (`kernel/src/virtio.rs:668`). No screenshot, no
   `pid 2 exited`.

The A23 stages below are historical and must be re-proven after the storage
fix (the A23 logs are the authority for those old runs):

5. SpiderMonkey JIT initialization, large `PROT_NONE` reservations,
   memfd/shared memory and `arch_prctl(ARCH_SET_GS)`.
6. Firefox `execve` of `/disk/firefox/gfxtest` and one or more
   `firefox-bin -contentproc ...` children; A23's `glxtest` timed out but its
   `about:blank` screenshot still succeeded.
7. `--screenshot` writes a PNG; the harness decodes it itself.

Known blockers and their exact shape:

* **ATA PIO `wait_drq` (current, first).** Exact RIP `0x01044daa`/`:488`,
  `kernel/src/ata.rs:306`, ATA status `0xd0` (BSY, no DRQ), traced LBA 909240
  single-sector read. The browser is past `main` and into headless GTK, but no
  screenshot can be produced. Storage-driver/QEMU-IDE fix is outside this
  workstream's kernel scope.
* **`gfxtest` spawn `EOPNOTSUPP`.** Firefox reports
  `Failed to spawn child process /disk/firefox/gfxtest (Operation not
  supported)`. The `clone3(CLONE_PIDFD)` case is **already handled**: live
  `kernel/src/linux.rs` checks `CLONE_PIDFD` before its known-unsupported mask
  and returns `ENOSYS`, exactly as glibc's fallback requires. The remaining
  `EOPNOTSUPP` therefore comes from a different clone3 flag (for example
  `CLONE_CLEAR_SIGHAND`, namespace flags or `CLONE_INTO_CGROUP`) or another
  syscall; capture a guest syscall trace with the rejected flags before
  implementing a fix. Do not repeat the old CLONE_PIDFD diagnosis.
* **Mozilla launcher `firefox`.** It is an `ET_EXEC` at virtual `0x200000`,
  below FerrumOS's `0x400000..0x1000000` Linux main-image window. Invoking it
  prints `linux: spawn error -8` (`ENOEXEC`). `firefox-bin` (the real PIE)
  is the working entry point.
* **No GTK/X11/Wayland session for Firefox.** The native Wayland compositor and
  native desktop are FerrumOS-native ABIs, not an X server or a GTK backend.
  Headless is the only measured path. A windowed claim requires a GTK3-capable
  display server, fonts, input and D-Bus, none of which this milestone adds.
* **D-Bus/GLib/logind.** GTK/GIO may probe a session bus; the native D-Bus M1
  broker speaks FerrumOS's native ABI, not the GLib/libdbus protocol over
  AF_UNIX. Headless Firefox tolerates the absence; desktop integration does
  not.
* **Content-process IPC / `glxtest` (A23-era, must be re-proven).**
  Chromium-style IPC uses >64 KiB iovecs, `SCM_RIGHTS` and `SO_PEERCRED`; A23
  raised the limits and reported that a content process could start, but
  `glxtest` still timed out and `sendmsg`/`recvmsg`/`pipe error`/`ENOTCONN`
  lines remained in the old logs. The current run did not reach IPC at all.
* **Sandbox/seccomp/namespaces.** The test env disables content/GPU sandboxing
  and has no seccomp filter or user namespaces. Firefox's default production
  posture is not achieved. Running with the sandbox enabled would be a
  different, unproven gate.
* **Fonts/fontconfig.** The image seeds `/etc/fonts.conf`, the bundle's
  `TwemojiMozilla.ttf` and (when present on the host) DejaVuSans. Text layout
  beyond the local test page, font fallback, and a real font database are not
  validated.
* **Network/TLS/trust.** FerrumOS has IPv4 e1000 and a native TLS/browser stack,
  but the measured Firefox path is local `file://`/`about:blank`. No Firefox
  HTTPS page, CA trust decision, OCSP/CRLite, proxy or DNS behavior is claimed.
* **GPU/WebRender.** No DRM/EGL/GLX for Firefox. Software WebRender is selected
  by the test env; performance and compositor integration are untested.
* **Zen.** Zen is a Firefox fork with the same Gecko/GTK/glibc/NSS shape. It was
  not downloaded or run here; treat it as an untested repeat of the Firefox
  gates.

## 6. What is not claimed

* Firefox is not "supported"; Zen is not supported.
* A white `about:blank` PNG is not a rendered website.
* `Mozilla Firefox 160.0.1` on the serial console is a version/startup proof,
  not proof that a tab, TLS connection, sandbox or window works.
* The native desktop/Wayland work is not Firefox parity and does not make GTK
  applications run.
* No security claim is made while the content/GPU sandbox is disabled and the
  `AT_RANDOM`/entropy history is what it is.

## 7. Smallest next steps

1. Fix the current ATA PIO `wait_drq` spin (storage-driver/QEMU IDE, or mount
   the Firefox data volume through AHCI/NVMe/USB/virtio). Until a Firefox
   sector read cannot wedge the kernel, no browser/profile change can run.
2. Re-run the measured headless page gate honestly: if the local three-color
   page does not produce non-background pixels, the next kernel/ABI blocker
   from `build/firefox-errors.log` is the task. If it does, the next gate is a
   second real page (CSS/layout/text) and a profile-restart round trip.
3. Fix the launcher path only if a real low image window is needed: either
   map a private 2..4 MiB user window for the `firefox` ET_EXEC or use
   `firefox-bin` in every documented invocation (already done).
4. For NSS, make `cert9.db`/`key4.db`/`pkcs11.txt` creation a required profile
   gate; then test a read-only trust store and a local HTTPS URL.
5. For a window, GTK3 needs a real X11 or Wayland `libwayland`/xdg-shell path,
   fonts, D-Bus and input. That is a display-server milestone, not a browser
   rewrite; do not claim the native desktop as a substitute.
6. Zen only after the Firefox headless and window gates are green.

## 8. History

The A23 branch (commit `c50dfe38`, rebased on `8fa17d73`) proved
`firefox-bin --version` on BIOS and UEFI, a 1366x768 RGBA
`about:blank` PNG, and the first content-process/IPC fixes. Those kernel
changes are now ancestors of main. This document replaces the earlier
feasibility report whose table described a pre-A23 kernel (single core, no
fork/exec, no AF_UNIX, no shared memory). Trust executable sources under
`kernel/src/`, `tests/firefox/` and `compat/firefox/` over prose.
