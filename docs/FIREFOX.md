# Real Firefox 160.0.1 on FerrumOS

**Status (2026-11-23): the real Mozilla Firefox 160.0.1 Linux x86_64 binary
executes through FerrumOS's Linux ABI and prints its version with exit 0. That
version proof is storage-dependent on the current tree: it passes cleanly with
a virtio-blk + FerrumFS2 data disk, while the default ATA + FerrumFS1 path can
stall in the kernel's polled ATA wait. Headless startup reaches
`*** You are running in headless mode.`, GLib/GTK, `gfxtest` and content-process
creation, but blocks in a polled storage completion before writing a PNG. The
writable profile is exercised; NSS creates no `cert9.db`/`key4.db`/`pkcs11.txt`.
No window, website render, current screenshot or trust database is claimed.
Firefox and Zen remain unsupported.**

This is not a Firefox reimplementation, a Linux VM or an emulator. Ring 3
executes the pinned Mozilla ELF files through FerrumOS's own `syscall` entry,
`ld.so`, shared-object loader, file-backed VM, threads and process layer. QEMU
TCG is only the test machine (this host has no `/dev/kvm`).

Measured on branch `firefox`, base main `d6b271c0`, rebased to current main
`1f20415e` for the final storage/virtio experiments. Host: Ubuntu 24.04 x86_64,
QEMU 8.2.2, 2048 MiB guest, BIOS and UEFI sequential under TCG.

## Results

| stage | result |
|-------|--------|
| BIOS boot | **PASS** on ATA/FFS1 and virtio-blk/FFS2 images |
| UEFI boot | **PASS** on the ATA/FFS1 image (QEMU `pc`); see UEFI/virtio caveat below |
| `firefox-bin --version` (BIOS, virtio+FFS2) | **PASS** — `Mozilla Firefox 160.0.1`, `linux: pid 2 exited (0)` |
| `firefox-bin --version` (BIOS, ATA+FFS1, c00ffc7d) | **PASS** — same banner/exit |
| `firefox-bin --version` (BIOS, ATA+FFS1, final 1f20415e) | **BLOCKED** — polled ATA `wait_drq` (storage-dependent regression) |
| `firefox-bin --version` (UEFI, ATA+FFS1, c00ffc7d) | **PASS** — same banner/exit |
| `firefox-bin --version` (UEFI, ATA+FFS1, final 1f20415e) | **BLOCKED** — polled ATA `read_sectors` (`kernel/src/ata.rs:310`) |
| `firefox-bin --version` (UEFI, virtio+FFS2, final 1f20415e) | **KERNEL #PF** — virtio BAR high mapping (`cr2=0xffffc60000400014`) |
| `firefox --version` (Mozilla launcher) | **BLOCKED** — `linux: spawn error -8`; `ET_EXEC` at `0x200000` is below the 4 MiB window |
| headless `--screenshot ... about:blank` | **BLOCKED** — reaches headless/GTK/`gfxtest`/children, then polled storage `wait_used`/`wait_drq`; no PNG |
| headless local three-color page | **NOT REACHED** — blank attempt blocks first |
| writable profile/NSS | **PARTIAL** — prefs/compatibility/extensions written; no NSS DB; `cookies.sqlite` 0 bytes |

This table deliberately separates storage backends: on this tree, "Firefox
runs" is not a single unconditional result. The clean final-main version PASS
is **BIOS + virtio-blk + FerrumFS2**; the ATA/FFS1 path that passed on
`c00ffc7d` does not reliably pass on `1f20415e`. The Firefox/profile code is
the same; the stall is below it in the kernel storage stack.

## Version proof (final main, BIOS, virtio+FFS2)

```
ferrum:/# linux /disk/firefox/firefox-bin --version
linux: build_stack enter argc=2 envc=12 argv0_len=25
linux: build_stack exit sp=0x7fffffffeb80
linux: pid 2 started (/disk/firefox/firefox-bin)
Mozilla Firefox 160.0.1
linux: pid 2 exited (0)
ferrum:/#
```

Boot log: `virtio-blk: vd0 ... probe=ok`, `disk: FerrumFS2 mounted at /disk`.
This is the real Mozilla binary; no VM. The same result was obtained on
`c00ffc7d` with ATA+FFS1 on BIOS and UEFI.

## Headless startup and exact storage blockers

Headless reaches the following (ATA/FFS1 c00 run; virtio/FFS2 shows the same
Firefox-side stage):

```
*** You are running in headless mode.
[2, Main Thread] WARNING: Locale not supported by C library.
        Using the fallback 'C' locale.: 'glib warning', ...
(firefox:2): Gtk-WARNING **: ...: Locale not supported by C library.
        Using the fallback 'C' locale.
[GFX1-]: FireTestProcess failed: Failed to spawn child process
        /disk/firefox/gfxtest (Operation not supported)

linux: build_stack enter argc=18 envc=29 argv0_len=25
linux: build_stack exit sp=0x7fffffffe780
linux: build_stack enter argc=18 envc=29 argv0_len=25
linux: build_stack exit sp=0x7fffffffe780
```

Then the kernel blocks in the polled block path. Observed variants:

* **ATA + FerrumFS1:** QEMU monitor CPL=0, RIP=`0x01044daa`/`0x01045ca0`,
  ATA status `0x1f7` = `0xd0` (BSY set, DRQ clear);
  `addr2line` = `ata::Ata::wait_drq` (`kernel/src/ata.rs:479/488`) inlined in
  `Ata::read_sectors` (`:306`). IDE trace last command: single-sector
  `sector=909240` (FerrumFS block 96759 = `/lib/libxkbcommon.so.0` offset
  114688).
* **virtio-blk + FerrumFS2:** monitor RIP=`0x01050f2b`, CPL=0;
  `addr2line` = `virtio::Transport::wait_used` (`kernel/src/virtio.rs:668`).
  The same stall occurs with `/tmp` profile (so it is not profile writes) and
  with or without QEMU `-snapshot`.
* **AHCI:** monitor RIP=`0x010467ff`; `addr2line` = `ahci::Port::issue`
  (`kernel/src/ahci.rs:279`); a second AHCI disk with FFS1 stalled even for
  `--version`.
* **UEFI + virtio:** kernel `#PF` at RIP=`0x0106fd24`,
  `cr2=0xffffc60000400014`, in the virtio BAR high-window mapping.

These are storage/driver blockers, not GTK, NSS, fontconfig, D-Bus or Chrome
IPC. A23's historical PNG is not a current result.

## `gfxtest` and launcher

`gfxtest` is a PIE with `/lib64/ld-linux-x86-64.so.2`. Firefox reports
`Failed to spawn child process /disk/firefox/gfxtest (Operation not supported)`
(EOPNOTSUPP). The likely Linux ABI gap is `clone3(CLONE_PIDFD)`/unsupported
flags returning EOPNOTSUPP instead of ENOSYS so glibc can retry `clone`; this
is separate from the storage stall.

The Mozilla launcher `firefox` is `ET_EXEC` at `0x200000`, below the
`0x400000..0x1000000` Linux main-image window; invoking it prints
`linux: spawn error -8`. `firefox-bin` is the real browser PIE.

## Writable profile and NSS

The profile is generated by `compat/firefox/stage-profile.py`, injected on the
writable FerrumFS partition, and passed with
`--profile /disk/firefox-profile/default`. After a headless run it contains:

| guest path | bytes | note |
|------------|------:|------|
| `default/prefs.js` | 2,946 | Firefox rewrote the staged 1,962-byte file |
| `default/compatibility.ini` | 157 | `LastVersion=160.0.1_20261116130455/20261116130455` |
| `default/extensions.json` | 6,971 | startup extension state |
| `default/cookies.sqlite` | 0 | SQLite file created but not initialized |
| `default/lock`, `.parentlock`, `.startup-incomplete` | 12/0/0 | startup did not complete |

**No `cert9.db`, `key4.db` or `pkcs11.txt` exists**, and nothing was faked.
NSS softokn was never reached far enough to initialize a DB; the zero-byte
`cookies.sqlite` matches an incomplete startup, not a working store. See
`docs/FIREFOX_PROFILE.md`.

## Bundle, library closure and image

| item | value |
|------|------:|
| Firefox tarball | 90,943,956 bytes (86.7 MiB), not committed |
| tarball SHA-256 | `844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119` |
| extracted bundle | 345,977,131 bytes (329.9 MiB), 51 files |
| `libxul.so` | 189,717,568 bytes |
| host `ldd libxul.so` closure | 89 libraries, 49,807,088 bytes (47.5 MiB) |
| `ld-linux-x86-64.so.2` | 236,616 bytes, SHA-256 `5fc0940888e9d2e1a00e66d6b1a559c36364ee867683652e1074fa576952cc3f` |
| evidence image | 1 GiB sparse, 422 MiB allocated, 768 MiB FerrumFS |
| default `make test-firefox` image | 2 GiB sparse, 1.5 GiB FerrumFS |
| final kernel flat binary | 3,897,568 bytes, load `0x01000000` |
| guest RAM | 2048 MiB |

`compat/firefox/stage-libs.py` writes the full per-library size/SHA-256
manifest to `compat/firefox/stage/manifest.json` (ignored). A path-free host
record is committed at `compat/firefox/closure-ubuntu2404-160.0.1.json`.
`ldd` reports no missing libraries.

Image layout (`compat/firefox/make_image.py`): MBR/stage1 at LBA 0, stage2 at
LBA 1, 64 MiB FAT32 ESP at LBA 2048, FerrumFS at LBA 135168, kernel after the
FerrumFS tail with a 64 MiB growth slot. The ESP's `\kernel.bin` is refreshed
from `build/kernel.bin` because the UEFI loader reads the FAT file; BIOS reads
the kernel at the relocated LBA from the stage2 header. `tests/net/fix_layout.py`
is **not** used (its header writer still records the old 1 MiB load address).

Guest contents:

```
/disk/firefox/**                 51 pinned Mozilla bundle files
/disk/lib/**                     89 host closure libraries (flat basename)
/disk/lib64/ld-linux-x86-64.so.2
/disk/firefox-profile/           profiles.ini + writable default/ profile
/disk/firefox-test.html          local three-color HTML test page
/disk/fonts/DejaVuSans.ttf       optional host font
/disk/etc/fonts.conf             fontconfig dirs + /tmp/fc-cache
```

## Gates

* `make test`: **36/36 BIOS PASS, 36/36 UEFI PASS**.
* `make test-linux`: **PASS** (Linux ABI + AF_UNIX/SCM_RIGHTS/memfd/PTY/poll IPC).
* `make verify`: **21/21 checks PASS** on both images.
* `make test-firefox` with the bundle cache absent: **exit 2**, exact
  `compat/firefox/fetch.sh` + `stage-libs.py` instructions, no pass claim.
* Standard `make test` does not depend on the Firefox cache.

## Reproduce

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH

compat/firefox/fetch.sh
python3 compat/firefox/stage-libs.py
python3 compat/firefox/stage-profile.py
make test-firefox

# reduced image used for the blocked headless evidence
python3 compat/firefox/make_image.py --disk-mb 1024 --fs-mb 768 \
    --out build/firefox-small3.img
python3 tests/firefox/firefox_test.py --mode bios --stage headless \
    --image build/firefox-small3.img --skip-image-build --timeout 600

# diagnostic backends used in the evidence table
FERRUM_QEMU_MACHINE=q35 FERRUM_QEMU_VIRTIO_BLK=build/virtio-fs.img \
  FERRUM_QEMU_SNAPSHOT=1 python3 tests/firefox/firefox_test.py \
  --mode bios --stage version --image build/ff-nofs.img --skip-image-build
```

`make test-firefox` exits 2 with the exact fetch command when the cached bundle
is absent; it never downloads anything itself. `FIREFOX_IMAGE=...` and
`FIREFOX_TIMEOUT=...` override the image/timeout for a focused run. The
diagnostic `FERRUM_QEMU_MACHINE`, `FERRUM_QEMU_VIRTIO_BLK`,
`FERRUM_QEMU_SECOND_DRIVE`, `FERRUM_QEMU_SNAPSHOT` and `FERRUM_QEMU_TRACE`
variables are documented in `tests/firefox/README.md`.

## Historical A23 milestone (not this run)

A23 (`c50dfe38`, on `8fa17d73`) recorded `Mozilla Firefox 160.0.1`,
`linux: pid 2 exited (0)` and a real 1366x768 RGBA `about:blank` PNG of 5763
bytes. Those bytes were measured on the A23 kernel/image, not on current main;
do not present them as a current screenshot. A23 also documented the `glxtest`
timeout, content IPC errors and the launcher low-window blocker.

## Smallest next steps

1. Fix the polled block completion paths (`ata::wait_drq`,
   `virtio::wait_used`, `ahci::Port::issue`) so a Firefox read/write cannot
   wedge the kernel; the ATA single-sector and virtio used-ring evidence is in
   `tests/firefox/evidence-2026-11-23.txt`. Also fix the UEFI virtio BAR
   high-window #PF.
2. Make `clone3` return ENOSYS for unsupported `CLONE_PIDFD` flags so
   `gfxtest`/content-process spawn can fall back to `clone`.
3. Then rerun the headless blank and local three-color page, require decoded
   PNGs, and make NSS `cert9.db`/`key4.db`/`pkcs11.txt` a required profile gate.
4. Only after that: GTK3/X11/Wayland display, D-Bus, fonts, TLS/trust, Zen.

## Honest statement

The real Firefox version banner and exit 0 are proven on current main with a
virtio-blk/FerrumFS2 data disk, and on `c00ffc7d` with ATA/FerrumFS1 on BIOS and
UEFI. On `1f20415e` the default ATA/FFS1 path stalls in the kernel's polled ATA
wait, so "Firefox runs" is not unconditional. Headless startup reaches
GLib/GTK and content-process creation but no current screenshot is produced;
NSS is not initialized. Firefox and Zen remain **not supported** until the
storage and ABI blockers above have their own green gates.
