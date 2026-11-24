# Real Firefox on FerrumOS: test harness

This directory drives the **real Mozilla Firefox 160.0.1 Linux x86_64**
binary through FerrumOS's own Linux ABI (`syscall`, `ld.so`, shared objects,
processes/threads).  It is not a Firefox/Gecko reimplementation and does not
use a Linux VM.

The 87 MiB tarball and 331 MiB extracted bundle are **not committed**.  The
harness never downloads them.

Historical evidence files in this directory mention the retired FerrumFS1
image format.  Current runs use FFS2 (`build/firefox-ffs2.img`); those files
are dated logs, not a supported configuration.

## One-time staging

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
compat/firefox/fetch.sh                 # pinned SHA-256; ~87 MiB download
python3 compat/firefox/stage-libs.py    # host ldd closure -> stage/lib
python3 compat/firefox/stage-profile.py # NSS SQL store + host CA bundle -> stage/profile
```

`stage/lib` is the host `ldd libxul.so` closure (89 libraries).  `stage/lib64`
contains `ld-linux-x86-64.so.2`.  `stage/manifest.json` records the tarball
size/hash, bundle file count/bytes, interpreter hash and every library's
size/hash.  `stage/` and `cache/` are git-ignored.

## Run

```sh
make test-firefox
```

The target fails fast (exit 2) with the exact fetch command when the cache is
absent.  When the cache exists it builds the normal kernel/ESP/hostfs, builds
one disposable image (2 GiB default), then runs BIOS and UEFI **sequentially**
under QEMU TCG.  Each firmware path boots from a fresh sparse copy of the image,
so profile/cache writes do not leak between runs.  `FIREFOX_IMAGE=<image>` and
`FIREFOX_TIMEOUT=<seconds>` allow a focused run without changing the default.

Page-cache build (2026-11-24, kernel 7c3b4c58): `--stage headless --timeout 600` **PASSED** on BIOS — Firefox printed `*** You are running in headless mode.`, exited 0, and wrote `/disk/ff-blank.png` (1366x768, 5,763 bytes, sha256 `6d46b98e...`); the host NSS query read 120 trusted roots from the guest profile.  No `gfxtest`/`EOPNOTSUPP` line appeared.  This is about:blank only; no real page/window/network/Zen claim.

The `page` stage on the page-cache-only image rendered the local three-colour
fixture (1366x768, 13,480 bytes, sha256 `3c99cae9...`, 8.6% non-background,
red/green/blue 2.75/2.75/2.75%) but did not return: the kernel logged an AF_UNIX
`sendmsg` ENOTCONN and Firefox a Chromium pipe error.  That is the T9 history.

On the combined page-cache+FFS2 kernel (`5ca08cfe`) the same page stage
**PASSED**: the same 1366x768/13,480-byte page PNG, shell prompt returned,
`linux: pid 2 exited (0)`, and the NSS query read 120 roots.  Two AF_UNIX
`sendmsg` ENOTCONN/Chromium pipe warnings remained in that log but did not
block exit.

After the AF_UNIX peer-close errno fix (`3d41e1e9`) the page stage was rerun on
a fresh 2 GiB image: **RESULT: PASS**, same PNG/sha256, exit 0 and shell
returned.  The old warnings collapsed to one non-fatal
`linux: sendmsg FAIL fd=57 data=112 fds=0 ctrl=0x0 -> -32` (EPIPE), and the
Chromium pipe error is gone.  This is still a local fixture screenshot, not a
window, network page or Firefox/Zen parity claim.  Proof artifacts are in
`evidence-2026-11-24/` (`page-local-epipe.log/.json`).

Current-main headless retest (2026-11-24, after native dynamic, shell UX and
epoll refs): `--stage headless --timeout 1200` is **RESULT: PASS** on BIOS.
The blank PNG is the same 1366x768/5,763-byte image (sha256 `6d46b98e...`),
Firefox exits 0, the shell returns and the NSS query reads 120 roots.  The
earlier 600 s retries reached content-process startup but timed out under
heavy multi-agent TCG load; that was not a browser regression.  Artifacts:
`evidence-2026-11-24/headless-current.log/.json` and `blank-current.png`.

Earlier measured status (2026-11-24, merged ATA DMA/ASLR/font/net-socket main):
`--version` passes on BIOS with virtio-blk+FFS2 and on ATA.  ATA bus-master DMA
is active (`ata0m: bus-master DMA enabled`, `first DMA read ok`), so the old
`ata::Ata::wait_drq`/`ata::insw` PIO stall is gone.  The 1200 s headless page
command timed out with no `/disk/ff-page.png`; its serial transcript shows 84+
full FFS2 commits of ~146..153 metadata blocks each at 250..1000 ms, with hot
kernel RIPs in `ffs2_rw::commit::refcount_items` and derived-tree B-tree work.
A shorter 180 s run on the clone3-`CLONE_CLEAR_SIGHAND` build reached only
`linux: pid 2 started`; at the timeout CPL=0 and RIP were in
`kernel/src/libc.rs::memset` (`rep stosb` count `0x14fdb`, ~86 KiB), with
`ibxul.so` retained in XMM, so the guest was still loading libraries and never
reached Firefox userspace or the `gfxtest` spawn.  That run is therefore **not**
evidence that clone3 fixed the earlier `gfxtest` EOPNOTSUPP; the FFS2
commit/page-cache merges need a longer retest.  No current guest PNG/page is
claimed.
The profile carries a real empty-password NSS SQL store (120 `C,,` CA roots,
host CA bundle); host Firefox opens/writes it and the harness extracts/queries
the guest copy.  Guest NSS open remains unproven.  See
`tests/firefox/evidence-2026-11-23-nss.txt` and `docs/COMPAT.md`.
`--stage all` marks remaining stages BLOCKED/not attempted instead of queuing
commands behind an unresponsive shell.

To isolate profile writes from FFS2 commit cost, boot the same image and run
the screenshot with an empty memfs profile (the PNG still lands on `/disk`):

```sh
mkdir /tmp/.mozilla
linux /disk/firefox/firefox-bin --headless --no-remote   --profile /tmp/.mozilla --screenshot /disk/ff-tmp.png   file:///disk/firefox-test.html
```

This is a diagnostic, not a replacement for the seeded-profile gate.

Diagnostic QEMU knobs used for the evidence matrix (not needed for the default
run): `FERRUM_QEMU_MACHINE=q35`, `FERRUM_QEMU_VIRTIO_BLK=...`,
`FERRUM_QEMU_SECOND_DRIVE=...`, `FERRUM_QEMU_SNAPSHOT=1`,
`FERRUM_QEMU_TRACE=/tmp/ide.trace`, `FERRUM_QEMU_CPU=qemu64`.

Focused invocations:

```sh
python3 tests/firefox/firefox_test.py --mode bios --stage version
python3 tests/firefox/firefox_test.py --mode bios --stage nss
python3 tests/firefox/firefox_test.py --mode bios --stage page
python3 tests/firefox/firefox_test.py --mode both --stage all
```

## Stages and PASS rules

| stage | command | PASS rule |
|-------|---------|-----------|
| boot | shell prompt | prompt appears |
| version | `firefox-bin --version` | `Mozilla Firefox 160.0.1` and `linux: pid N exited (0)`; PASS on BIOS+UEFI |
| wrapper | `firefox --version` | informational; known ET_EXEC-at-0x200000 blocker is `BLOCKED`, not PASS |
| nss | host Firefox opens a profile copy, guest boots with seeded DB, DB extracted | host Firefox exit 0 + `cert9.db` written + 120 roots readable; guest DB still queryable with same root count. Guest startup may be BLOCKED. |
| headless blank | `--screenshot /disk/ff-blank.png about:blank` | real PNG decodes, dimensions >= 320x240, expected white page (currently blocked after GTK by ATA PIO) |
| headless page | `--screenshot /disk/ff-page.png file:///disk/firefox-test.html` | real PNG decodes and contains non-background red/green/blue paint |

`about:blank` is white by definition.  A white image is evidence that the
screenshot pipeline wrote a PNG, not evidence that a website rendered.  The
page stage uses `tests/firefox/page.html` (three colored blocks plus text) and
requires decoded non-background pixels.

Outputs (git-ignored `build/`):

```
build/firefox-bios.log, build/firefox-uefi.log   serial transcripts
build/firefox-test.log                           combined transcript
build/firefox-errors.log                         classified blockers/errors
build/firefox-report.json                        sizes, hashes, PNG metrics, profile files
build/firefox-<mode>-blank.png                   about:blank screenshot
build/firefox-<mode>-page.png                    local-page screenshot
build/firefox-host-nss.png                       host-Firefox NSS proof (white blank)
```

The harness reports the staged NSS policy (`nss-policy.json`: 120 roots, `C,,`,
SHA-256s), the host-Firefox open/write proof, and the extracted guest
`cert9.db`/`key4.db`/`pkcs11.txt` with a `certutil -L` root count.  It never
fakes a certificate store and never turns a blocked guest start into a
page-render PASS.  See `docs/COMPAT.md`.
