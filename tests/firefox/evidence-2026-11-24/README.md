# Firefox 160.0.1 headless proof (2026-11-24)

Two real Mozilla Firefox 160.0.1 Linux x86_64 runs through the FerrumOS Linux
ABI, both BIOS + QEMU TCG.  They are headless screenshots, not a window,
network page or Firefox/Zen parity claim.

## Artifacts

| File | Meaning |
|---|---|
| `blank-about.png` | `about:blank` screenshot, 1366x768, 5,763 bytes, sha256 `6d46b98e36b72d6efcb94c2d245345ed5460d394305e41bdf723d29c231c8f77` |
| `headless-blank.log` / `.json` | serial + harness report for the blank run |
| `page-local.png` | local three-colour fixture screenshot, 1366x768, 13,480 bytes, sha256 `3c99cae9998a695ba7bfaea73a6153a3ff4dc51fbf769c083c11a37589cb0e36` |
| `page-local.log` / `.json` | serial + harness report for the combined page run |

Both PNGs are committed as small evidence files; the 2 GiB sparse test images
are not committed.

## Blank about:blank

Kernel: `7c3b4c58` (RAM-scaled page-cache merge, before the FFS2 incremental
commit merge), `build/kernel.bin` 12,489,984 bytes.  Command, from the
page-cache worktree:

```sh
python3 tests/firefox/firefox_test.py --mode bios --stage headless \
    --timeout 600 --log /tmp/firefox-pagecache-headless.log \
    --json /tmp/firefox-pagecache-headless.json
```

Result: `RESULT: PASS`.  The serial contains:

```text
linux /disk/firefox/firefox-bin --headless --no-remote \
  --profile /disk/firefox-profile/default --screenshot /disk/ff-blank.png about:blank
*** You are running in headless mode.
linux: pid 2 exited (0)
```

The harness decoded `/disk/ff-blank.png` as 1366x768, 5,763 bytes, 0.0%
non-background (the expected white `about:blank`).  The host NSS query read
**120 trusted `C,,` roots** from the guest profile, which contains
`cert9.db`, `key4.db` and `pkcs11.txt`.  No `gfxtest`, `Operation not
supported` or `EOPNOTSUPP` line appears in the successful trace.

## Local page

Kernel: `5ca08cfe` (page-cache + FFS2 incremental-commit merge),
`build/kernel.bin` 12,518,656 bytes, `__kernel_end 0x1f50000`,
`__stack_top 0x1fd0000`.  Command, from the combined worktree:

```sh
python3 tests/firefox/firefox_test.py --mode bios --stage page \
    --timeout 600 --log /tmp/firefox-combined-page.log \
    --json /tmp/firefox-combined-page.json
```

The harness built the 2 GiB image with the combined kernel and the local
fixture `file:///disk/firefox-test.html`.  Result: `RESULT: PASS`.

```text
*** You are running in headless mode.
linux: pid 2 exited (0)
ferrum:/#
```

The harness decoded `/disk/ff-page.png` as 1366x768, 13,480 bytes,
**8.6% non-background**, with red/green/blue each **2.75%** of the frame (the
three-colour local fixture).  The host NSS query again read 120 roots.

Two non-fatal warnings remain in the page serial log:

```text
linux: sendmsg FAIL fd=58 data=112 fds=0 ctrl=0x0 -> -107
[Parent 2, ProcessHangMon] WARNING: pipe error: Transport endpoint is not connected
linux: sendmsg FAIL fd=60 data=112 fds=0 ctrl=0x0 -> -107
```

The process still exited 0 and the shell prompt returned.  These AF_UNIX
ENOTCONN/pipe warnings are a remaining IPC cleanup/debug item, not a
screenshot failure.

## AF_UNIX peer-close retest

Kernel: main `3d41e1e9` with the AF_UNIX peer-close fix, before the later
browser-userland rebuild.  The same page command ran on a fresh 2 GiB image:

```sh
python3 tests/firefox/firefox_test.py --mode bios --stage page --timeout 600 \
    --log /tmp/firefox-peerclose-page.log --json /tmp/firefox-peerclose-page.json
```

Result: `RESULT: PASS`, the same 1366x768/13,480-byte PNG and sha256
`3c99cae9998a695b...`, exit 0, shell returned, NSS 120 roots.  The two old
`sendmsg ... -> -107` AF_UNIX ENOTCONN warnings and the Chromium pipe warnings
collapsed to one non-fatal:

```text
linux: sendmsg FAIL fd=57 data=112 fds=0 ctrl=0x0 -> -32
```

That is `EPIPE`, the host-Linux peer-close errno.  Transcripts:
`page-local-epipe.log` and `.json`.  This is still a local fixture screenshot,
not a window/network/Zen claim.

## Limits

- BIOS only; QEMU TCG only; no physical hardware.
- Headless `about:blank` and a local fixture only: no HTTP/network page, no
  window/toplevel, no X11/Wayland, no Zen.
- The guest profile is written and host-queryable; guest NSS-open is not
  independently asserted beyond the successful Firefox run and profile files.
- This is not Firefox, SpiderMonkey or Zen parity, and not a security audit.
