# Linux compatibility targets: Firefox, GTK, WebKitGTK, QuickJS, Boa and Blitz

FerrumOS runs unmodified Linux x86_64 ELF binaries through its own Linux ABI:
ring 3 executes the real program, the kernel provides `syscall`/`sysret`, the
dynamic loader, file-backed mappings, processes/threads and the descriptor
model.  QEMU is the test machine, not a Linux kernel or a VM inside FerrumOS.
There is no Linux kernel, no emulator and no reimplementation of the programs
below.

This document separates four kinds of evidence:

* **guest-proven** — asserted by a harness on a booted FerrumOS guest;
* **host-proven** — the same artifact was exercised on host Linux (for example
  Firefox opening a profile) and is not a guest claim;
* **blocked** — the harness records a specific failure and does not convert it
  into a pass;
* **not attempted** — no implementation or test exists in this tree.

Status vocabulary follows `docs/README.md`: Implemented, Bounded, Partial,
Design only, Not implemented.  "Firefox parity" and "WebKit parity" are never
claimed.

## Summary

| Target | State | Gate |
|---|---|---|
| Firefox 160.0.1 `--version` | Partial: recorded passes on BIOS virtio-blk+FFS2, BIOS ATA and (older evidence) UEFI ATA; UEFI was not repeated in the latest sample | `make test-firefox` (`version` stage) |
| Firefox headless page render | **BIOS guest-proven**: about:blank PASS on current main (1366x768, exit 0, shell returned, NSS 120) and local three-colour page PASS on the combined build; no network/real-page parity | `make test-firefox` (`headless`, `page`) |
| Firefox Wayland window (blank M1) | **BIOS/QEMU TCG guest-proven 2026-11-25**: q35/virtio-gpu, 1280x800, real `xdg_toplevel` title/appid, QMP pixels; no page/network/NSS/Zen | `make test-firefox-window` |
| Firefox headless real HTTP page (host fixture) | **Stage added 2026-12-05; red on every run so far, no PASS recorded.** `headless-net` fetches a page over the guest e1000/slirp TCP path and PASSes only if the host serves the GET *and* Firefox writes its own PNG with the page's colour blocks. On the lane's clean BIOS TCG run Firefox announced headless mode but never served the GET, wrote no PNG and never exited; the serial shows profile writes going through the slow FFS2 commits (`ffs2: slow commit ... ms=36342/40259/34691`) and no further main-thread progress (`build/firefox-net-headless.{log,json}`, `result = FAIL`). The stage now launches with the seeded profile and a stage-sized wait (as the working `headless` stage does); this path does not use the e10s content-frame handoff, so it neither confirms nor refutes the window-page result | `firefox_test.py --stage headless-net` (FAIL) |
| Firefox external HTTPS page and local media (QEMU slirp) | **Manual probes 2026-12-18/19**: with `network.dns.disableIPv6=true`, `network.trr.mode=5` and `network.http.http3.enable=false` in the test profile, a BIOS/q35/TCG boot rendered `https://example.com/` (title `Example Domain`, content pixels), the YouTube homepage (full UI), and the `Me at the zoo` watch page (title, player container, channel, recommendation thumbnails). YouTube's player returned its server-side "Sign in to confirm you're not a bot" gate for this host IP on both the watch page and a page-referred embed, so YouTube playback is **not** claimed. `compat/firefox/build-libavcodec.sh` now enables H.264/AAC/VP8/VP9/AV1 decoders and `window_image.py` stages them for every window/desktop image; a local H.264/AAC MP4 played in the real Firefox window (title `MEDIA-LOCAL-OK`, QMP test-pattern pixels, no decode errors; RAM profile + TCG tb-size 1024). The network prefs are also emitted by `compat/firefox/stage-profile.py` and `tests/firefox/window-prefs.js` | manual probes; future `window-external`/media gates |
| Firefox local page inside the Wayland window | **BIOS guest-proven under the real e10s content sandbox 2026-11-28**: the page-cache reverse-map reclaim fix removed the content-frame stall; the `file:// Content` process reports `Seccomp: 2` / `NoNewPrivs: 1`, one content process, and QMP paints 189,588 red / 189,036 green / 170,940 blue px plus a 16,668-px dark-text band. Committed evidence is `tests/firefox/evidence-2026-11-28-mmapfix/` (KVM); the audio-page TCG runs map the same e10s path but do not paint because media startup blocks (see audio row) | `make test-firefox-window-page` (PASS evidence; rerun on the loaded TCG host is slow) |
| Firefox HTML audio through the native PulseAudio server | **Headless PASS (2026-11-30)**: real Firefox decodes the 784 Hz WAV via a pinned FFmpeg 7.1 `libavcodec.so.61` staged at `/disk/lib`, opens the native PulseAudio v20 server with real libpulse/cubeb, and QEMU's HDA WAV capture shows RMS 4073, peak 12000, 784 Hz 250.88x its neighbours. The **sandboxed** `window-audio` gate is still blocked at AudioIPC; a 2026-11-30 merged-kernel check (ffx-next `2a3cfc8d`) reaches the content/media utility and `PLAYING`, and the state server receives the states, but there is no Pulse client/stream and the WAV is a 44-byte header. The headless PASS is non-sandboxed and makes no QMP-pixel/toplevel claim. See `tests/firefox/evidence-2026-11-30-audio-nss/` and `tests/firefox/evidence-2026-11-30-merged-audio-blocked/` | `make test-firefox-audio-headless` (PASS); `make test-firefox-window-audio` (BLOCKED at AudioIPC) |
| Firefox profile/NSS store | **Guest PASS (2026-11-30)**: Firefox completed a mutual-TLS HTTPS GET with client cert `CN=FerrumOS NSS Client` (serial `46E134318F5BE3C5C50EEC00E353D785E35307BA`), proving cert9.db/key4.db were opened and used; QMP 1280x800 page pixels (red/green/blue 189,588/189,036/110,556, white band 88.14%, 17,466 text px) and `Seccomp: 2`/`NoNewPrivs: 1`. The profile is an FFS2-seeded store copied to `/tmp` (8.49 s, zero lazy FFS2 commits); direct FFS2 writes showed 35–58 s commits and timed out | `make test-firefox-window-nss` (PASS) |
| Firefox window pointer/keyboard input | **Red: no PASS recorded.** `window-input` loads `file:///disk/window-input.html` and PASSes only if the page's own listeners flip the toggle's scanout colour and mirror typed text into the `xdg_toplevel` title. A clean BIOS TCG run maps the toplevel (1128x861), keeps a sandboxed `file:// Content` process (`Seccomp: 2`, `NoNewPrivs: 1`, 58 sandboxed tasks) and returns the shell, but paints **zero** fixture pixels, so no `INPUT-GEOM` handshake and no pointer/key proof runs (`build/firefox-window-input-bios.json`, `result = FAIL`). Delivery through the compositor is proven separately by `make test-wayland` (evdev pointer/`KEY_A` via QMP into a `wl_seat` client) | `make test-firefox-window-input` (FAIL) |
| GTK3 window | Guest-proven in the recorded BIOS/UEFI run | `make test-gtk` |
| GTK4 window | Guest-proven in the recorded BIOS/UEFI run | `make test-gtk` |
| Session launcher / `.desktop` parser | Guest-proven: list, JSON, show, start, TryExec availability | `make test-de` |
| Sway 1.9 + wlroots 0.17 nested (Linux ABI) | Guest-proven: wayland backend, pixman, output + GTK3 client, QMP input/pixels; `ferrum-sway` is fully package-installed and `make test-dm-sway` proves the DM login lane | `make test-de`, `make test-dm-sway` |
| Weston 13 nested (Linux ABI) | Bounded: wayland backend + pixman + static kiosk shell; patched source build, not in the package gate | none |
| GTK3 session shell | Guest-proven: panel, settings dialog, drawing client under Sway | `make test-de` |
| WebKitGTK / WebKit2 | Not attempted | none |
| QuickJS 2024-01-13 | Guest-proven through the Linux ABI | `python3 tests/javascript/qjs_test.py` |
| Boa 0.21.1 Linux binary | Guest-proven through the Linux ABI | `python3 tests/javascript/boa_test.py` |
| Terminal coding agents (Node 22/18, Claude Code 2.1.112) | Guest-proven: Node versions/async/DNS/TLS, git/ripgrep, Claude `--version`/`--help` and a local HTTPS `/v1/messages` request.  PTY TUI and the native Bun OpenCode/Claude binaries are recorded blockers.  Details: `tests/cli-agents/README.md` | `make test-cli-agents` |
| Blitz headless renderer | Prototype, test-gated reference path | `make test-blitz` / `test-blitz-uefi` |
| X11 via Xwayland 24.1.6 (rootless) | Guest-proven with a real `libX11` probe and `xeyes` on the `wl_shm` compositor; Broadway absent; no Xorg/XWM property bridge/GLX/EGL/GBM | `make test-x11` |
| EGL/GBM/GLES/Vulkan for Firefox or WebKit | Not present | none |
| Firefox, Zen, WebKitGTK as supported browsers | Not supported | — |

All guest results were measured under QEMU TCG on a machine without `/dev/kvm`; physical-hardware validation is not claimed.

## What it takes to run an external Linux binary

| Requirement | FerrumOS behavior |
|---|---|
| Static executable | `ET_EXEC`; the shell's `linux` path reads at most 8 MiB of image and the Linux main-image policy allows a 12 MiB low-window image at `0x400000..0x1000000` |
| Dynamic executable | `PT_INTERP` must name `/lib64/ld-linux-x86-64.so.2` or `/disk/lib64/ld-linux-x86-64.so.2`; the kernel maps the interpreter and starts it with `AT_BASE`/`AT_PHDR`/`AT_ENTRY` |
| Shared libraries | No system glibc is present; the host `ldd` closure must be staged under a guest directory and reachable through `LD_LIBRARY_PATH` |
| Stack | Linux initial stack with argc/argv/envp, two NULL terminators, auxv ending in `AT_NULL`, 16-byte alignment |
| Writable state | FFS2 `/disk` is writable; `/tmp` is heap-backed; `/dev/shm`, memfd, `SCM_RIGHTS` and file-backed `mmap` exist |
| Threads | glibc pthreads, clone/futex/TLS and timed waits are implemented |
| Security | classic-BPF seccomp filters, no-new-privs and a bounded `bpf(2)` eBPF subset (array/hash maps, verifier, socket filters, PROG_TEST_RUN) exist; there is no user or network namespace |
| Display | The shipped Wayland `wl_shm`/xdg-shell compositor and DRM/KMS exist; X11 runs as real rootless Xwayland 24.1.6 (`make test-x11`); EGL/GBM/GLES and Vulkan WSI do not |
| IPC | Native D-Bus broker/client and AF_UNIX/SCM_RIGHTS exist; there is no GLib/libdbus session bus, logind or portal service |
| Fonts | `system/fonts/` is staged at `/disk/fonts` with `/disk/etc/fonts/fonts.conf` (DejaVu, Noto, Droid Sans Fallback); the native browser/console use the Spleen 8x16 bitmap instead of fontconfig |
| Test machine | QEMU TCG; the bundled test paths do not use KVM |

`kernel/src/linux.rs` gives programs whose name contains `firefox` a fixed test
environment: `LD_LIBRARY_PATH=/disk/firefox:/disk/lib:/disk/lib64`, `HOME=/tmp`,
`XDG_RUNTIME_DIR=/tmp`, `MOZ_HEADLESS=1` only when the command line contains
`--headless`, `LANG=C.UTF-8`, `FONTCONFIG_FILE=/disk/etc/fonts.conf`, the GPU
sandbox/process disables and `MOZ_FORCE_DISABLE_E10S=1`.  It no longer sets
`MOZ_DISABLE_CONTENT_SANDBOX`; the window test's launcher enables the content
sandbox explicitly, while the direct/headless path remains a documented
single-process (no-content-sandbox) path.  Other
programs get the default `LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/
x86_64-linux-gnu` from the dynamic spawn path.

Evidence: `kernel/src/linux.rs` (`interpreter_path`, `spawn`,
`spawn_dynamic_ex`, `firefox_env`), `kernel/src/linux_abi/elf.rs`,
`kernel/src/linux_abi/layout.rs`, `docs/LINUX_ABI.md`.

## Firefox 160.0.1

### Pin, bundle and harness contract

The pinned build is Mozilla Firefox 160.0.1 for Linux x86_64, tarball SHA-256
`844d8a77aa4672a08ded949b6206f84d91bb82f6637c090fd58c3126e9d44119`.
`compat/firefox/fetch.sh` downloads and verifies it into the git-ignored
`compat/firefox/cache/`; `stage-libs.py` records the host `ldd libxul.so`
closure; `stage-profile.py` seeds the NSS profile; `make_image.py` builds the
disposable image.  The committed path-free closure record
`compat/firefox/closure-ubuntu2404-160.0.1.json` lists 51 bundle files,
89 host libraries (49,807,088 bytes) and the glibc 2.39 host interpreter.

The bundle is **not committed** (`compat/firefox/cache/` is git-ignored).  This
workspace has the staged 160.0.1 bundle; a clean checkout must run
`compat/firefox/fetch.sh` and `stage-libs.py`, and `make test-firefox` exits 2
with those commands instead of skipping silently.  The status below is the
harness contract plus the dated evidence files; the latest 180 s run is
recorded in `tests/firefox/README.md`.

The harness never downloads anything itself.  `FIREFOX_IMAGE=<image>` and
`FIREFOX_TIMEOUT=<seconds>` override the image and timeout; the default image is
a 2 GiB sparse hybrid with a 1.5 GiB FFS2 data partition.  BIOS and UEFI run
sequentially on fresh sparse copies so profile writes do not leak between runs.

### Version stage

PASS requires both `Mozilla Firefox 160.0.1` on the serial console and
`linux: pid N exited (0)`.

| Recorded backend | Result |
|---|---|
| BIOS + virtio-blk + FFS2 | **PASS** — banner and exit 0 |
| BIOS + ATA + FFS2, current tree | **PASS** — `ata0m: bus-master DMA enabled`, first DMA read ok, banner and exit 0 |
| UEFI + ATA + FerrumFS1 (older tree) | version passed on an older commit; not re-run in the latest sample |
| UEFI + virtio-blk + FFS2 (older tree) | kernel #PF in the virtio BAR high-window mapping; not re-run in the latest sample |
| AHCI second disk (FFS1, older tree) | historical stall in `ahci::Port::issue`; not part of the current FFS2 path |

The older ATA PIO stall is gone: the current ATA path uses bus-master DMA with
a byte-identical PIO fallback.  UEFI is not re-verified in the latest sample;
the default `make test-firefox` harness runs both firmware paths, so a pass
must be read from that run's own serial log.  This is not an unconditional
"Firefox runs" claim.

Evidence: `tests/firefox/firefox_test.py` (`version` stage),
`tests/firefox/evidence-2026-11-23.txt`, `compat/firefox/closure-ubuntu2404-160.0.1.json`.

### Headless startup and what is blocked

The recorded pre-page-cache headless run reaches:

```text
*** You are running in headless mode.
WARNING: Locale not supported by C library. Using the fallback 'C' locale.
[GFX1-]: FireTestProcess failed: Failed to spawn child process
        /disk/firefox/gfxtest (Operation not supported)
linux: build_stack enter argc=18 envc=29
```

A page-cache build (`7c3b4c58`) later cleared the headless about:blank stage on
BIOS: Firefox printed `*** You are running in headless mode.`, exited 0, wrote a
1366x768 blank `/disk/ff-blank.png`, and the host query read all 120 trusted
roots from the guest profile.  No `gfxtest`/`EOPNOTSUPP` line appeared in that
trace.  This is an about:blank screenshot, not a real page or window.

The `page` stage on the page-cache-only image rendered the local three-colour
fixture (1366x768, 13,480 bytes, 8.6% non-background, red/green/blue
2.75/2.75/2.75%) but did not return (T9): the kernel logged an AF_UNIX
`sendmsg` ENOTCONN and Firefox a Chromium pipe error.

On the combined page-cache+FFS2 build (`5ca08cfe`) the same page stage passed:
`RESULT: PASS`, the same 1366x768/13,480-byte page PNG, `linux: pid 2 exited
(0)`, the shell prompt returned, and the NSS query read 120 roots.  Two
`linux: sendmsg FAIL ... -> -107` AF_UNIX ENOTCONN/Chromium pipe warnings
remained in that log; after the peer-close errno fix (`3d41e1e9`) a retest is
also `RESULT: PASS`, with one non-fatal `sendmsg FAIL ... -> -32` EPIPE line and
no Chromium pipe warning.  This is a local fixture screenshot, not a window,
HTTP/network page or render-parity claim.

The pre-page-cache page command then timed out at 1200 s.  Its serial transcript shows
84+ full FFS2 commits of ~146..153 metadata blocks each at 250..1000 ms, with
hot kernel RIPs in `ffs2_rw::commit::refcount_items` and derived-tree B-tree
work.  ATA bus-master DMA is active, so the disk driver is no longer the
blocker; the cost is FFS2 commit metadata.  No `/disk/ff-page.png`, `linux: pid
2 exited` or page render is produced.  `gfxtest` returned `EOPNOTSUPP` on its
spawn path in earlier traces; the 1200 s ATA page trace produced no
`EOPNOTSUPP`, but the failure is not proven fixed.  `clone3(CLONE_CLEAR_SIGHAND)`
is now supported and its gate passes (`CLONE3-OK`/`MODERN-OK`).  A 180 s
clone3-build run was too short: it stalled in kernel `memset`/library loading
and never reached Firefox userspace or the `gfxtest` spawn, so it neither
confirms nor refutes the clone3 fix.

The harness does not treat a blocked startup as a pass:

* `blank` PASS needs a decoded PNG of at least 320x240 for `about:blank`;
* `page` PASS needs a decoded PNG of `file:///disk/firefox-test.html` with
  non-background red/green/blue paint;
* `--stage all` marks later stages BLOCKED when an earlier stage leaves the
  shell unresponsive, and `make test-firefox` fails if a requested screenshot
  or version result is missing.

In the earlier blocked runs, `make test-firefox` could not be a green gate:
version passed on the tested BIOS paths but not every backend, and the headless
blank/page stages were blocked in FFS2 commit metadata.  The current-main
headless about:blank and local-page stages are PASS in
`tests/firefox/README.md`; the window-page result below is separate and also
does not use the network.
The blank Firefox Wayland `xdg_toplevel` M1 and the opt-in local-page stage
(`file:///disk/window-page.html`, QMP red/green/blue blocks plus white band and
dark text inside the visible toplevel) are proven on BIOS/QEMU TCG. The
network gate (`window-net`) separately proves one HTTP→HTTPS redirect, a
test-CA-trusted HTTPS load and a rejected-certificate page. There is no X11
surface, tabs, cookies, public-Web-PKI, Zen run or site compatibility claim.
The window test profile bypasses
Firefox's first-run Terms-of-Use/data-reporting window modal
(`termsofuse.bypassNotification`, `datareporting.policy.*`) because the modal
subdialog does not paint on the M1 compositor and its 50% backdrop would cover
the page; this is a test-profile setting, not a browser feature.

The opt-in local-page run (2026-11-25, same q35 BIOS/TCG path) is **PASS**:
`file:///disk/window-page.html` inside the 1128x752 visible Firefox toplevel
painted red/green/blue blocks of 124,214 / 123,868 / 124,214 px
(14.64 / 14.60 / 14.64% of the visible rectangle), a white band at y=289..432
that is 86.29% near-white with 20,431 dark text pixels, and blocks starting at
y=454.  Committed evidence `tests/firefox/evidence-2026-11-25/window-page.png`
sha256 `8d7cf2b039001941619f989a6421164ee6695fc1529fe09620c255cb3805d466`,
`.log` `083e6f51c6b6d9ed8d9877adc180e1274f75ad966c30aa451729392c5797171b`,
`.json` `3af51a8e2306ad9c1135dd2679796063943e61124e83c7b7c3bd9eb16e0f53cd`;
image sha256 `7baada5447ce638df883944d2e0c8d6352414f56e937468148d78164325553b7`.
That 2026-11-25 PASS predates the sandbox gate (the kernel then forced
`MOZ_DISABLE_CONTENT_SANDBOX=1` + `MOZ_FORCE_DISABLE_E10S=1`), so it is kept
only as historical colour evidence.  The current e10s proof is
`tests/firefox/evidence-2026-11-28-mmapfix/`: the page-cache reverse-map
reclaim fix removed the content-frame stall, and the default sandboxed
multi-process launch now paints the same fixture from a `file:// Content`
process with `Seccomp: 2` and `NoNewPrivs: 1` (189,588 / 189,036 / 170,940
block px, 16,668 text px; `window-page.png` sha256
`96fd6a59ed6482e6bed9d75239d78d73d95a0009582b4167ba80f8c58c1ece9b`).
The real page is still a test fixture, not a website-parity result.

Evidence: `tests/firefox/firefox_test.py` (`headless`, `page`, `window-page`,
`all`), `tests/firefox/README.md`, `tests/firefox/evidence-2026-11-23.txt`,
`kernel/src/linux.rs` (clone3 flag validation and the `CLONE_CLEAR_SIGHAND`
path).

### Profile and NSS store

`compat/firefox/stage-profile.py` creates a real writable profile, not a text
stub:

| File | Source |
|---|---|
| `cert9.db`, `key4.db` | host `certutil -N -d sql:<dir> --empty-password` (real NSS SQLite) |
| `pkcs11.txt` | NSS internal-module/token policy; `configdir` rewritten last to `sql:/disk/firefox-profile/default` |
| `ca-bundle.crt` | host CA bundle copied verbatim |
| `nss-policy.json` | NSS version, source, SHA-256s, root count and `C,,` trust policy |
| `prefs.js`, `user.js` | deterministic test preferences |

The host CA roots from the Mozilla bundle are imported with `certutil -A -n
'Ferrum CA: <name>' -t C,,`; the recorded store contains 120 roots with
TLS-server trust only.  `make_image.py` requires `cert9.db`/`key4.db`/
`pkcs11.txt` by default and refuses a text-only profile unless
`--allow-no-nss` is passed.

**Host-proven:** the same pinned `firefox-bin` run on host Linux against a copy
of the profile exits 0, writes `cert9.db` (its SHA-256 changes), still lists 120
roots and produces a 1366x768 white `about:blank` PNG.  This proves the
generated database is one real Firefox opens and writes, on the host.

**Guest NSS mutual-TLS gate (`make test-firefox-window-nss`, PASS 2026-11-30):** the
gate imports a generated PKCS#12 client identity into the disposable profile's
real `cert9.db`/`key4.db` (`pk12util`, then `certutil -M -t u,u,u`), imports
the test CA with `C,,` trust, and starts the HTTPS listener with
`ssl.CERT_REQUIRED`.  The guest completed the handshake and fetched the page;
the server recorded `client_cert_cn=FerrumOS NSS Client` and serial
`46E134318F5BE3C5C50EEC00E353D785E35307BA`.  QMP 1280x800 proof: visible
toplevel `16,48 1128x861`, red/green/blue 189,588/189,036/110,556 px, white
band 88.14%, 17,466 dark text px, content `Seccomp: 2` / `NoNewPrivs: 1` (45
sandboxed tasks).  The run uses `/firefox-profile-ram`, a copy of the real
FFS2-seeded store whose only change is `pkcs11.txt`'s
`configdir='/tmp/profile'`; the guest copies it to `/tmp` in 8.49 s and opens
both SQL DBs from RAM with zero lazy FFS2 commits.  A direct FFS2 profile
attempt produced 35–58 s COW commits and timed out before the toplevel map;
that is the quantified blocker the RAM strategy removes.  This is not FFS2
persistence of browser writes and not a public-Web-PKI claim.  Evidence:
`tests/firefox/evidence-2026-11-30-audio-nss/`.

**HTML audio through the native PulseAudio server
(`make test-firefox-audio-headless`, PASS 2026-11-30; `window-audio`, blocked
at AudioIPC):** the image adds `window-audio*.html`, a deterministic 784 Hz/
48 kHz WAV, the native `/disk/bin/pulseaudio` (protocol v20), the host libpulse
closure and a pinned real FFmpeg 7.1 `libavcodec.so.61` built by
`compat/firefox/build-libavcodec.sh`.  The sandboxed media utility process
loads `/disk/lib/libavcodec.so.61` from its allowed path; the headless fixture
then reaches `LOADING, METADATA, DATA, CANPLAY, PLAYING ... DONE`, the native
server accepts a real libpulse client and creates a 48 kHz mono stream, and
QEMU's independent HDA WAV capture has RMS 4073, peak 12000 and a 784 Hz bin
250.88x its neighbours.  The sandboxed **window** audio gate still reaches only
`PLAYING`: no `PULSE-CLIENT-ACCEPT`, no `AudioIPC Client` thread, and Firefox
forces `media.cubeb.sandbox=true` while the content sandbox is enabled
(`sendmsg` to the AudioIPC endpoint returns EPIPE).  The PASS is therefore the
headless, `--ferrum-no-content-sandbox` + `media.cubeb.sandbox=false` path and
makes **no content-sandbox, QMP-pixel or toplevel claim**.  Firefox's clean
exit after the screenshot was not observed; that shutdown hang is a separate
blocker.  The 6 s fixture produced ~23 s of stream under TCG while keeping the
784 Hz pitch; that timing stretch is recorded, not hidden.  Evidence:
`tests/firefox/evidence-2026-11-30-audio-nss/`.

A 2026-11-30 merged-kernel check (`ffx-next` `2a3cfc8d` = main `49925655`'s
AF_UNIX/epoll fixes + futex fix `6cae1a9e`) with the full FFS2-seeded RAM
profile starts the content/media utility and gets the state server's
`LOADING, METADATA, DATA, CANPLAY, PLAYING` (`slow_requests=1`,
`state_requests=6`), but still logs `media.cubeb.sandbox: true`/
`media.audioipc.stack_size: 262144`, produces no `PULSE-CLIENT-ACCEPT`/
`PULSE-STREAM-NEW`, and leaves a 44-byte WAV.  The AudioIPC content->parent
handshake remains the blocker.  Evidence:
`tests/firefox/evidence-2026-11-30-merged-audio-blocked/`.


Preferences disable disk cache, telemetry, safebrowsing/update endpoints and
OCSP; force software WebRender; and the default profile sets
`media.cubeb.backend=null` (the audio-gate image overrides it to `pulse`).  The content sandbox is a
real Linux level 3 policy for the non-headless about:blank window: the
disposable profile requests `security.sandbox.content.level=3`, `moz-launch`
does not set `MOZ_DISABLE_CONTENT_SANDBOX`/`MOZ_FORCE_DISABLE_E10S`, and the
harness proves `Seccomp: 2` plus `NoNewPrivs: 1` on the live content-process
leader's `/proc/<pid>/status`.  `MOZ_SANDBOX_LOGGING=1` records the broker
policy and `using seccomp tsync` lines.  There is still no GPU process/EGL,
so `MOZ_DISABLE_GPU_SANDBOX=1`/`MOZ_DISABLE_GPU_PROCESS=1` remain and are
never presented as content-sandbox parity.

The local-page gate now claims a real e10s sandbox pass: the
`tests/firefox/evidence-2026-11-28-mmapfix/` run paints the fixture from a
`file:// Content` process with `Seccomp: 2` and `NoNewPrivs: 1`; the earlier
single-process diagnostic is no longer the only green page render.

A separate, newer stage (`make test-firefox-window-input`, added 2026-12-05)
drives a pointer/keyboard fixture through the same sandboxed e10s launcher.
On its own clean BIOS TCG run it did **not** paint that fixture (zero fixture
pixels, no `INPUT-GEOM` line), so it is red and proves nothing about input;
input delivery itself is proven separately by `make test-wayland`, which
drives evdev pointer/`KEY_A` through QMP into a `wl_seat` client. That result
does not retract the evidenced window-page PASS above, which used a different
fixture and image; the two runs are recorded as what they measured.
Linux level 1 was removed upstream (it is clamped to 2), and level 4 needs
user namespaces, id maps and the chroot helper, which this kernel does not
implement; level 3 is the highest real level demonstrated.
The kernel's Firefox environment still forces single-process for the
direct/headless path and does not disable the content sandbox.

#### Historical: where the multi-process local page stopped (measured 2026-11-26; superseded)

An earlier reading of this blocker was "the content process parks in `poll`
right after binding the Wayland globals, so either the parent never sends the
first `PBrowser` message or the child never notices".  The gated kernel
tracing below **disproves** that: the child is not parked and the transports
are not idle.  Measured on the default multi-process, level-3 launch
(`FERRUM_FIREFOX_PAGE_IPCDIAG=1`, evidence in
`tests/firefox/evidence-2026-11-26/`):

| Observation | Measured value |
|---|---|
| content leader state at every 20 s snapshot | `runnable`, never sleeping |
| content thread-group CPU | **~1.6–9.3 % of one core** (see the correction below) |
| content `epoll_wait` returns with 0 events | 0 |
| content `memfd_create` | 2 |
| content `recvmsg` / `sendmsg` | 66 / 23 traced, plus fd-bearing messages |
| content fds received through `SCM_RIGHTS` | yes (`fds=1` recv) |
| boot-wide `sendmsg`/`recvmsg` totals at 200 s | 60,273 / 60,343, 103 fds each way |
| largest payload in either direction | 4,852 bytes |
| largest content memfd | 597,168 bytes |
| content `clock_gettime` | ~11,000 per 20 s (~565/s, `CLOCK_MONOTONIC`/`BOOTTIME`) |
| QMP pixels in the content area | 0 red / 0 green / 0 blue |

So the content process is alive, scheduled, exchanging IPC in both directions,
receiving descriptors, and creating memfds — but in that sample it never
allocated a framebuffer-sized shared surface (1128x861x4 is ~3.9 MiB; its
largest memfd was 597,168 bytes) and never sent a display list or frame larger
than 4 KiB.  The UI process keeps committing its own blank buffer, so the
missing link is a *content-side* render product, not emption or wake-up.

**Correction (re-measured 2026-11-26):** the "~42 % of the core" figure above
was wrong and is retracted.  Reading the snapshot deltas instead of the
cumulative counter gives the thread group's real occupancy over consecutive
20 s windows: **3.7 %, 9.3 %, 1.6 %, 2.2 %, 4.4 %** of one core
(`cpu_ticks` 7369 → 8110 → 9968 → 10298 → 10745 → 11626 at
t = 111.8/131.8/151.8/171.8/191.8/211.8 s).  The child is therefore *idle and
waiting*, not spinning: its `clock_gettime`/`futex`/`epoll_wait` mix is a
normal idle event loop whose poll timeouts expire, not a busy-wait.  That
matters for the diagnosis, because a spinner would point at a broken timer
deadline; an idle child that never receives work points at the frame/publication
handoff — consistent with the compositor-side observation that the content
pipeline `1500000000` gets exactly one `RecvSetDisplayList` and zero
`CompositeToTarget`.  The leader still reports `runnable` at each snapshot;
`runnable` here describes the task state the scheduler records, and is not
evidence of CPU consumption.

Two claims that used to sit here are wrong on this tree and are retracted:

* **Font loading is not the discriminator.**  `[GFX1]: no fonts - init: 1
  fonts: 7 loader: 0` is *not* specific to the failing page: the committed
  **PASS** run for the sandboxed multi-process `about:blank` window
  (`tests/firefox/evidence-2026-11-25-sandbox/window-map.log`) contains the
  same annotation and the same `#PF` at `libxul.so` fileoff `0x6f1de45`
  (`cr2=0x0`, the `MOZ_CRASH_UNSAFE` null store from
  `gfxFontGroup::GetDefaultFont` in `gfx/thebes/gfxTextRun.cpp`, Firefox 160
  source).  A text-free, font-free fixture (`window-page-minimal.html`, no
  text and no `font-family`) also paints 0 pixels under e10s.  The crashing
  process in every sample is `WebExtensions`, not the `file:// Content`
  renderer, so it cannot be the reason the content frame is missing.
* **The content process does produce display lists.**  With `--ferrum-gfxlog`
  the parent compositor logs two `WebRenderBridgeParent` pipelines: root
  chrome (`PipelineId 1300000000`, `root 1`, 17× `RecvSetDisplayList`) and one
  **non-root** pipeline (`PipelineId 1500000000`, `root 0`) with a
  `RecvSetDisplayList`.  So "no display list is ever sent" is not what the
  evidence shows for the compositor side; what is missing is that the page's
  own content never reaches the visible surface.

The A/B matrix narrows the failure to e10s itself, not the environment, the
fixture or the sandbox:

| Configuration (same image, same kernel, same page) | Result |
|---|---|
| default: e10s + level-3 content sandbox (the gate) | **FAIL**, 0/0/0 px |
| e10s, content sandbox disabled (`FERRUM_FIREFOX_PAGE_NOSANDBOX=1`) | **FAIL**, 0/0/0 px |
| text-free/font-free fixture under e10s (`FERRUM_FIREFOX_PAGE_MINIMAL=1`) | **FAIL**, 0/0/0 px |
| single-process (`FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1`, diagnostic only) | **PASS**, 18.07/18.01/18.07 % + 20,386 text px |
| the same fixture served over `http://` (`FERRUM_FIREFOX_PAGE_URL`, `Web Content`) | **FAIL**, 0/0/0 px |
| `file://` with `browser.tabs.remote.separateFileUriProcess=false` (`Web Content`) | **FAIL**, 0/0/0 px |
| newer local `main` kernel (10 unpublished commits incl. 256 MiB memfd) | **FAIL**, identical |

The `http://` row rules out Firefox's dedicated `file:// Content` remote type
and its broker file-read policy: the host HTTP access log records the guest's
`GET /window-page.html 200`, the live content leader is `Web Content` with
`Seccomp: 2`/`NoNewPrivs: 1`, and the frame still has 0 red/green/blue pixels.
The `separateFileUriProcess=false` row routes the same `file://` document into
that normal `web` content process and also paints 0 px, so the remote-type
split is exonerated directly.  Both URLs also show the same GFX signature: the
content process logs `PresShell::Paint, first paint` and `Completed
transaction id 1`, the parent `WebRenderBridgeParent` gets
`RecvSetDisplayList` for the non-root content pipeline (`PipelineId
1500000000 root 0`) but never calls `CompositeToTarget`/`MaybeGenerateFrame`
for it (only for the chrome pipeline).

So the page renders correctly when the same code runs in-process, and the
sandbox is not the blocker (it fails identically with the sandbox off).  This
is a precise negative result: the remaining work is the e10s content
renderer's frame-publication path, not the environment, fonts, the sandbox,
`file://` routing, the broker read policy, IPC wake-up or the network layer.

Two follow-up measurements (2026-11-26, default sandboxed e10s launch) narrow
this further and **retract "the content process is idle and blocked"**:

* **The content leader is not parked.**  The new per-thread park record
  (`ipc-diag park`, see below) reports
  `pid=49 name=file:// Content state=runnable in_syscall=1 nr=7 ... held_ms=113`
  and `held_ms=44` on successive 20 s snapshots, i.e. 44–113 ms inside
  `poll(2)` at each sample and never in a blocking `recvmsg`/`read`/`futex`.
  It also has `cpu_ticks` 7,520 → 8,862 → 9,157 across those snapshots.  A
  process blocked on a synchronous IPC reply would sit in `recvmsg` for the
  whole interval; this one does not.
* **The fixture is read by the parent, not by the content process.**  The
  `ipc-diag open` trace fires exactly once:
  `ipc-diag open pid=58 tgid=3 name=StreamT~ns #125 path=/disk/window-page.html`
  — a *parent-process* StreamTransport thread, i.e. a network/stream channel.
  The content leader (pid 49) only ever receives the initial 8×4096-byte
  setup burst plus small control messages, and after the fixture open there
  are **no further traced send/recv pairs at all**.
* **A real pref cannot turn the shared font list off in this build.**  Firefox
  160.0.1 gates `fontlist::FontList` unconditionally
  (`gfx/thebes/gfxPlatformFontList.cpp:InitFontList`, release source): the
  `gfx.e10s.font-list.shared` pref that later trains added does not exist in
  this libxul.  Enumerated `gfx.*font*` strings in the shipped bundle are only
  `gfx.font-list-omt.enabled`, `gfx.font_loader.delay`,
  `gfx.bundled-fonts.activate`, `gfx.missing_font(s).notify`,
  `gfx.downloadable_fonts.*` and `gfx.font_rendering.*`.  The child therefore
  cannot be made to build its own list, and it does complete the handshake
  anyway (it logs `fontinit` and reaches `PresShell::Paint, first paint`).

**Decisive measurement (2026-11-26, corrected 2026-11-27): the navigation DOES
reach the content process, and the failure is in the child's replacement-channel
setup after a successful redirect.**  An earlier revision of this section said
"the parent log contains zero occurrences of the URL, so the navigation never
reaches any content process".  That was a **harness artefact, not a
measurement**: `clip_log()` in `tests/firefox/firefox_test.py` kept only a
400 KB head and a 40 KB tail of each per-process `MOZ_LOG` body, and the
parent's document-load lines sit at about byte 907,000 of a ~1.53 MB log, so
the clip deleted exactly the lines being looked for.  The raw serial
transcript from that same run — every byte Gecko's `cat` wrote — contains 24
occurrences of `window-page`, 9 `OpenDocument` lines and 70
`DocumentLoadListener` lines.  `clip_log()` now retains every
navigation-evidence line from the omitted middle (see `GFX_LOG_EVIDENCE`), and
the report records per-process counters under `gfx_navigation`;
`tests/firefox/log_evidence_test.py` locks both in on the host.

With the unclipped transcript, the parent-side chain is complete and correct:

* `DocumentLoadListener [..] OpenDocument [uri=file:///disk/window-page.html]`
* `ProcessIsolation DocumentLoadListener MaybeTriggerProcessSwitch [.. uri=file:///disk/window-page.html ...]`
* `IsolationBehavior File` / `Selecting specific remote type (file)` /
  `Process Switch Abort: type (file) is compatible` — the tab is already in a
  `file` content process, so no process switch is needed.
* `DocumentLoadListener::TriggerRedirectToRealChannel [.. aDestinationBrowsingContext=a aDestinationProcess=-1]`
* `DocumentLoadListener RedirectToRealChannelFinished [.. aRv=80004005]`

and the child (a real `file:// Content` process, `Seccomp: 2`) receives it:

* `DocumentChannel ctor [.. uri=file:///disk/window-page.html]`
* `DocumentChannelChild RecvRedirectToRealChannel [.. uri=file:///disk/window-page.html]`
* `DocumentChannelChild OnRedirectVerifyCallback [.. aRv=0x00000000]` — the
  redirect verify callback **succeeds**.
* `DocumentChannel ShutdownListeners [.. status=80004005]`
* `DocLoader OnStopRequest[..](documentchannel:file:///disk/window-page.html) status=2147500037`
  (`2147500037 == 0x80004005`, `NS_ERROR_FAILURE`),
  `mDocumentOpenedButNotLoaded=false`.

So the command line/tab-creation path is **not** the blocker: the URI is
parsed, the tab is created from it, process selection agrees, and the child
accepts the redirect.  The failure is the child's *replacement* channel — the
real `nsIChannel` opened after `RecvRedirectToRealChannel` — which returns bare
`NS_ERROR_FAILURE` before any `nsStreamPump`/`nsPipe` line (both are still
zero), i.e. inside `BeginPumpingData`/`OpenContentStream` rather than in the
async-copy stage.  The kernel `open` trace agrees: the only process that ever
opened `/disk/window-page.html` in the traced run is the **parent's**
`StreamT~ns` thread (`ipc-diag open pid=58 tgid=3 name=StreamT~ns #125
path=/disk/window-page.html`), never the content process, so the child's
replacement channel fails before it reaches the file.

That also explains why every fix aimed at the child's *renderer* (viewport
size, fonts, sync IPC, shared memory) changed nothing: the child never gets a
document to render.

Per-process stream accounting from the same run (full `nsPipe`/`nsStreamPump`
logging enabled) locates the break precisely:

| process | `nsPipe` lines | `nsStreamPump` lines |
|---|---|---|
| Parent 3 | 8,734 | 2,094 |
| `Web Content` child | 198 | 114 |
| `file:// Content` child | **0** | **0** |

The `file://` child creates its `StreamTransport` pool (`thread limit [25]`,
`idle thread limit [4]`) but never spawns a thread from it and never creates a
pipe, so its channel fails **before**
`nsInputStreamPump::AsyncRead` reaches
`nsStreamTransportService::CreateInputTransport`.  That is the same place the
`CSMLog` block ends, which is why the remaining candidates are all inside
`nsFileChannel::OpenContentStream` / `MakeFileInputStream` and the few
`nsBaseChannel::AsyncOpen` statements before `BeginPumpingData`.

Two hypotheses are **excluded by measurement**, not by argument:

* The sandbox is not denying the fixture.  `SandboxBrokerPolicyFactory::
  GetContentPolicy()` gives a `file://` content process
  `RemoveAllDenyRules()` + `AddTree(rdonly, "/")` at level 3, and the broker
  log records no denial.  The `[3] Sandbox: policy for
  /disk/window-page.html: 1 -> 3` line is the parent's broker policy, not a
  child denial.
* The failure is not one of the content-security checks.  Every pre-early-
  return check in `doContentSecurityCheck` that can fail returns
  `NS_ERROR_CONTENT_BLOCKED` (`0x804b0002`) or `NS_ERROR_UNEXPECTED`, not bare
  `NS_ERROR_FAILURE`; the observed status is exactly `0x80004005`.

The one call on that path that can turn a *syscall* result into bare
`NS_ERROR_FAILURE` is `nsLocalFile::StatFile()` -> `NSRESULT_FOR_ERRNO()` ->
`nsresultForErrno()`, whose `default:` returns `NS_ERROR_FAILURE` for any
errno outside its table (`ENOSYS`, `EIO`, `EINVAL`, `ENODEV`, `EFAULT`, ...).
That is exactly the `stat` the content sandbox routes through
`SECCOMP_RET_TRAP`, which is the root cause fixed in T104/T105: the trap was
not emulated, the `stat` returned `ENOSYS`, and `nsresultForErrno` turned it
into the bare failure.

The kernel-side failed-syscall histogram was itself defective until this
branch: eight "first seen" slots were already full of benign pairs
(`openat`/`newfstatat` `ENOENT`, `futex` `ETIMEDOUT`, `recvmsg` `EAGAIN`), so
it silently dropped the late `ENOSYS` that was the answer.  It is now a
64-slot direct-mapped table with an explicit `dropped` counter, plus an
ordered `ipc-diag fail-trace` that decodes the path argument.

Two parent-side candidates were tested and **eliminated** by A/B:

* **Broken Places database.**  The run does log
  `PlacesUtils.sys.mjs: TypeError: can't access property
  "executeBeforeShutdown", db is undefined`, so the Places database never
  opens.  But a run with `places.enabled=false`,
  `places.history.enabled=false` and session restore disabled paints the
  same 0 red pixels, so Places is a symptom of the profile staging, not the
  cause of the blank frame.  (The pref file is kept as
  `tests/firefox/window-prefs-no-places.js` for the record.)

  The staging defect itself is now fixed and measured.  The staged profile
  shipped no `places.sqlite`, so Firefox created one in the guest, and every
  SQLite file the guest creates stayed **0 bytes** — including
  `permissions.sqlite`, `cookies.sqlite` and `storage.sqlite`, while
  `prefs.js` (a plain `write(2)` path) grew normally.  The cause is
  `pwrite64`: it returned `ESPIPE` for every regular file while `pwritev`
  worked, and SQLite lives in its own library here (`libmozsqlite3.so`) and
  writes its pages with `pwrite64`.  `kernel/src/linux.rs` now routes
  `pwrite64` through the same `write_at_user` primitive as `pwritev`
  (`tests/linux/pwrite_probe.c`, wired into `make test-linux`).

  `compat/firefox/stage-profile.py` now has the pinned binary build the real
  Places schema and stages it (1 703 936 bytes after `VACUUM`, 20 tables,
  `PRAGMA user_version` 88, 2 default bookmarks, `quick_check` ok).  Measured
  A/B on the same kernel and harness, differing only in whether the profile
  ships that file: without it the run logs the `executeBeforeShutdown`
  `TypeError` once (`PlacesUtils.sys.mjs:1633`) and the guest's
  `places.sqlite` is 0 bytes; with it the `TypeError` occurs **zero** times
  and the guest's database is still valid after the run (`quick_check` ok,
  `user_version` 88, a `moz_bookmarks`-`moz_places` join returns its rows).
  Places therefore now opens cleanly, and the pixel proof is unchanged: the
  same 0 red/green/blue pixels with a mapped 1128x752 toplevel.  Places is
  fixed and is **not** the cause of the blank frame.
* **Session restore supplying the tab.**  The staged profile has no
  `sessionstore.jsonlz4`/`recovery.jsonlz4` (only a `.keep`), sets
  `browser.sessionstore.resume_from_crash=false` and `browser.startup.page=0`,
  and the unclipped transcript shows the tab's document load naming the
  fixture URI directly in `DocumentLoadListener OpenDocument`, so the startup
  tab comes from the command line, not from restored history.  This matters
  because a URL visible in the URL bar is otherwise ambiguous between "a fresh
  load was requested" and "restored history is being shown".

#### Environment and compositor contributions: measured, not involved

The environment the content process runs under was checked directly, because
a missing service or a wrong path at the *system* level would look exactly
like a channel failure.

* **The environment is complete, not inherited by accident.**
  `/disk/bin/moz-launch` is spawned with `envc=0` (`linux: build_stack enter
  argc=20 envc=0` in the traced transcript), so every variable Firefox sees is
  set explicitly by `tests/firefox/moz_launch.c`.  `XDG_RUNTIME_DIR=/tmp/xdg`,
  `HOME=/tmp/home`, `TMPDIR=/tmp`, the `XDG_*_HOME`/`XDG_DATA_DIRS`,
  `FONTCONFIG_*`, `GCONV_PATH`, `XKB_CONFIG_ROOT`, `GSETTINGS_*`,
  `GDK_BACKEND=wayland`, `WAYLAND_DISPLAY=/run/wayland-0` and
  `MOZ_ENABLE_WAYLAND=1` are all present, and `MOZ_HEADLESS`,
  `MOZ_DEFAULT_PREFS` and `DISPLAY` are unset.  `envc=54` on the Firefox exec
  is that full set plus the kernel's Linux-task additions.
* **`WAYLAND_DISPLAY` is a display name, not a filesystem path.**  The
  hardcoded `/run/wayland-0` is correct: the protocol resolves it against
  `XDG_RUNTIME_DIR` only when it is *relative*.  A leading `/` makes libwayland
  connect to that absolute socket, which is where the shipped compositor
  listens (`WAYLAND-READY socket=/run/wayland-0`).  The toplevel maps, so the
  socket is proven good; nothing on the content-channel path consults it.
* **`XDG_RUNTIME_DIR=/tmp/xdg` is 0700 and writable** (`mkdir`+`chmod` in the
  launcher), which is what GLib requires; a bad value would have aborted GTK
  before the window existed.
* **The MIME database is staged and reachable where Firefox looks.**
  `make_image.py`/`window_image.py` copy the host `shared-mime-info` tree to
  `/share/mime`; `/disk` is the FFS2 mount root and `XDG_DATA_DIRS` starts with
  `/disk/share`, so `/disk/share/mime` is the live database.  The `file`
  remote type additionally gets `AddTree(rdonly, "/")` from
  `SandboxBrokerPolicyFactory::GetContentPolicy`, so the content process can
  read it even though the explicit whitelist does not name it.
* **No sandbox denial exists on the failing path.**  The level-3 policy log
  for the `file://` child lists `/disk/window-page.html` as readable
  (`Sandbox: policy for /disk/window-page.html: 1 -> 3`), the
  `SANDBOX-PROC` snapshot shows the child's real content threads (`gmain`,
  `HTML5 Parser`, `JS Watchdog`, `RemVidChild`, `Worker Launcher`), and the
  transcript contains **zero** `SandboxBroker: denied` lines in every recorded
  run.  A broker denial would also be logged before the failure, and there is
  none.
* **The compositor is not on this path.**  The `file` child never created a
  `StreamTrans` thread (`SANDBOX-PROC` has none for tgid 70, while the
  extension child tgid 28 has five), so it never reached
  `NS_MakeAsyncNonBlockingInputStream`, which is where an `wl_shm`/memfd
  dependency would live.  Its Wayland state is irrelevant: the toplevel and
  its buffers are created by the **parent** (`client=0`, `WAYLAND-TOPLEVEL`,
  `WAYLAND-MAP` 1128x861), which is also the process that opened the fixture.
  Upgrading the compositor to xdg-shell v5 and adding `wl_surface.enter`
  therefore changes nothing here, as predicted once the corrected chain was
  known.

So the environment contributes **nothing** to this failure, and no harness
variable needs changing.  The remaining candidate is inside the child's own
`CreateRealChannelForDocument`/`BeginPumpingData`, after
`doContentSecurityCheck` returns OK — a Firefox-side channel-construction
issue on this kernel, not a FerrumOS environment gap that the harness can
paper over.

#### Measured compositor contribution: none, and the guest did not reach it

The xdg-shell v5 work was kept and verified on its own terms, but it is not
on the failing path and no pixel claim is made:

* **The real browser accepts the new compositor.**  Running the *same*
  Firefox 160.0.1 bundle against `build/diskbin/wayland` on the host (the
  Linux-ABI compositor runs headless there) connects and maps a toplevel:
  `WAYLAND-CAPABILITIES ... bits=[1,2,3]`, `WAYLAND-SURFACE-ENTER`, and
  `WAYLAND-MAP ... 1024x768`.  So advertising v5, sending
  `configure_bounds`/`wm_capabilities`, and sending `wl_surface.enter` are
  compatible with the shipped browser, not merely with the test client.
* **In the guest the browser never connects.**  After `execve` the guest
  serial has no `WAYLAND-CLIENT` accept and no Gecko output; the QMP monitor
  sample puts the CPU in the kernel at `ahci::Port::issue`
  (`kernel/src/ahci.rs:319`) with no AHCI timeout log.  The browser is still
  being paged in from the polled AHCI disk when the harness times out, so
  the window-page gate does not exercise the compositor at all in this run.
* **The first two gate attempts were blocked by this lane's harness change,
  not by Firefox.**
  `moz_launch.c` briefly `stat()`ed the resolved Wayland socket and aborted
  with `MOZ-LAUNCH-WAYLAND-MISSING` when it was not a filesystem object.  On
  FerrumOS an AF_UNIX socket is a kernel object, not a VFS inode, so
  `stat("/run/wayland-0")` returns ENOENT while `connect()` succeeds.  The
  preflight is removed; only the inherited-`WAYLAND_DISPLAY` improvement
  remains (a desktop-launched Firefox keeps its parent's compositor socket).

* **A missing or unopenable file.**  The content process's failed `openat`
  calls are only benign ENOENTs: `/proc/self/cgroup`,
  `/sys/devices/system/cpu/{possible,present}`,
  `/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/2.10.0/loaders.cache`,
  `/dev/shm/dummy`.  Nothing resembling the fixture or a Gecko resource.

A kernel-side contributor was found and fixed on the way: `prctl` rejected
`PR_SET_VMA` (Firefox's `about:memory` mapping labels) 92 times per run with
`EINVAL`, and Gecko maps an unrecognised errno to bare `NS_ERROR_FAILURE` —
the exact code the load aborts with.  Implementing it did not make the gate
pass, so it is merged on its own merit, not as the fix.

#### The child's side of the replacement channel (kernel IPC trace)

The Gecko log names the abort but not what the child did about it, because
`MessageChannel` logs only send/receive sequence numbers.  The payload-marker
and channel-window trace in `kernel/src/linux.rs` answer it at the syscall
level (opt-in: `FERRUM_FIREFOX_PAGE_IPCDIAG=1` -> `FERRUM_LINUX_IPC_DIAG=1`;
off by default, set by no gate).

Process inventory for a failing multi-process run (`ipc-diag proc`, one line
per live Linux thread group, leader `comm` is Gecko's remote type):

| tgid | leader name | threads | role |
|---|---|---|---|
| 2 | `/disk/bin/wayland-shipped` | 1 | compositor |
| 3 | `/disk/bin/moz-launch` (argv tail `file:///disk/window-page.html`) | 60 | browser parent |
| 41 | `WebExtensions` | 26 | extension content process |
| 46 | `Socket Process` | 5 | socket process |
| 53 | `forkserver` | 1 | forkserver |
| 65 | `RDD Process` | 3 | RDD |
| **73** | **`file:// Content`** | **17** | **the document's content process, `Seccomp: 2`, `NoNewPrivs: 1`** |
| 115 | `MainThread` | 6 | late utility |

So the parent **does** construct the browser child for the `file://` remote
type and the URI **does** cross the channel.  Counted in the bytes the kernel
copies into the peer's receive queue (`ipc-diag needles`, whole run, both
directions): `window-page=20`, `file://=37`, `about:blank=84`,
`moz-extension=167`.  Per thread group (`ipc-diag fx`): parent `tgid=3`
sent 3 / received 7, content `tgid=73` sent 7 / received 3, on the same
endpoint pair (`send_sock=26 recv_sock=26` in the parent's table,
`send_sock=27 recv_sock=27` in the child's — the two ends of one socketpair).

The first fixture message is the document handoff:

```
ipc-diag fx payload sendmsg role=parent pid=3  tgid=3  sock=26 bytes=596
    hits: window-page=1 file://=7 ... text="...file:///disk/window-page.html..."
ipc-diag fx payload recv    role=child  pid=77 tgid=73 sock=27 bytes=596
    hits: window-page=2 ...      text="...file:///disk/window-page.html..."
```

What the child sends back in the abort window is the decisive measurement.
Between `RecvRedirectToRealChannel` / `OnRedirectVerifyCallback aRv=0x00000000`
(child **accepts**) and `ShutdownListeners status=80004005`, the child sends
**zero** messages and receives **zero** messages beyond the redirect itself.
Its entire run contains two synchronous sends, both before the navigation and
both answered:

```
Child 73: D/ipc Send seqno=-3 ... Got reply msgName=PWebRenderBridge::Msg_EnsureConnected latency=147ms
Child 73: D/ipc Send seqno=-9 ... Got reply msgName=PCompositorBridge::Msg_FlushRendering  latency=225ms
```

There is no request for a file descriptor, a MIME registration, a permission
or a URI, no pending sync message and no reply that fails to arrive.  The
child's failed-syscall histogram in that window is empty of anything related
to the document (`ipc-diag cfail`; the pre-existing benign ENOENT set is
`/proc/self/cgroup`, `/sys/devices/system/cpu/{possible,present}`,
`gdk-pixbuf` loaders cache, `/dev/shm/dummy`), and the child never opens
`/disk/window-page.html` at all — `nsStreamPump` and `nsPipe` are zero in the
child, 11,194 lines in the parent.

That combination localises the failure precisely: the child accepts the
redirect, then fails *synchronously and locally* while constructing its
replacement `nsIChannel` — before it issues any IPC and before it opens the
file.  It is not waiting for the parent, and the parent is not withholding
anything.

**The failing step, named from the interaction of the two processes' logs.**
`DocumentChannel` logging is enabled at five modules, and the parent-side
`DocumentLoadListener` lines for the fixture are:

```
61589 RedirectToRealChannel  (this=7eeea002b8c0)
61598 TriggerRedirectToRealChannel aDestinationBrowsingContext=a aDestinationProcess=-1
61600 RedirectToRealChannel [this=7eeea002b8c0] aRedirectFlags=4, aLoadFlags=3d0004
62278 RedirectToRealChannelFinished [aRv=80004005]
62279 FinishReplacementChannelSetup [aResult=80004005]
```

and the child reports the same status at line **19835**, i.e. ~42,000 parent
log lines *before* the parent learns it.  The status therefore originates in
the child and travels back over the channel; the parent's
`RedirectToRealChannelFinished aRv` is a received result, not a local failure.

The distinguishing difference from the eight redirects that succeed in the
same run is mechanical and exact:

| Redirect | `FinishReplacementChannelSetup` | `ResumeSuspendedChannel` |
|---|---|---|
| 8 extension `moz-extension://` pages | `aResult=0` | called, 1:1 |
| 1 `file:///disk/window-page.html` | `aResult=80004005` | **never called** |

and for the fixture only, a `RemoteLzyStream` actor is created
(`Parent 3: RemoteLzyStream` appears at 61604–61608, immediately after
`RedirectToRealChannel` at 61600) while the parent's `nsInputStreamPump` is
resumed at 61603 — i.e. the parent is ready to feed the replacement channel —
and then nothing further happens on that listener until the child's error
arrives.  So the parent had already set up the remote-stream half of
`FinishReplacementChannelSetup` and then had no document bytes to deliver
until the error completed the load.  (That the parent is *blocked on a child
reply* is the consistent reading of this sequence, not a separately measured
fact: the reply itself is not logged.)

The remaining defect is inside the child's own channel setup
(`DocumentChannelChild::RecvRedirectToRealChannel` ->
`FinishReplacementChannelSetup` -> first `AsyncOpen`), which is where a
`nsIFileChannel`/`nsFileChannel` construction or a `LoadInfo`/`nsresult`
mapping would return a bare `0x80004005`.  A child-side diagnostic (not
another parent-side routing A/B) is what the next attempt needs; the kernel
trace already rules out the parent, the channel's existence, the sandbox, and
a syscall/errno cause in the child's abort window.

The single-process diagnostic (`FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1`, never a
gate pass) paints the same fixture (47,388 red / 47,256 green / 62,728 blue
pixels, committed in `tests/firefox/evidence-2026-11-25-sandbox/`).  In that
configuration there is **no content process at all** (`SANDBOX-PROC` count 0,
`MOZ-LAUNCH-SANDBOX content=disabled e10s=disabled`), so no replacement
channel, no cross-process redirect and no `DocumentChannelChild` exist: the
document channel runs in the parent, where its `nsFileChannel` construction
succeeds.  That is why the same code path paints in-process and dies
out-of-process, and it means a child-side diagnostic (not another parent-side
routing A/B) is what the next attempt needs.

A **harness** contributor was also found and fixed: the shared Firefox bundle
cache (`compat/firefox/cache`) is written by every live run, and a running
Firefox creates its update-staging directory `updated/` (a full second copy of
the bundle) plus `updates/`, `.parentlock`, `active-update.xml` and
`updates.xml` inside it.  `make_image.py`'s bundle walk picked those up, so the
window image grew a duplicate `/firefox` and the build aborted with a racing
`FileNotFoundError` when a file vanished mid-walk.  The walk now prunes exactly
that runtime state and is verified to yield **exactly** the pinned tarball's 51
files; `tests/firefox/bundle_walk_test.py` is the host regression test.

**Lifecycle/crash measurement (2026-11-27): no content process faults, is
killed, exits or is respawned in the handoff window.**  The parent and child
document-channel chain above leaves one possibility open that no sampled
descriptor probe can rule out: the `file:// Content` child accepts the redirect,
then fails its replacement channel with bare `NS_ERROR_FAILURE` and never pumps
a stream — exactly the observable shape of *contained* fault (a `SIGSEGV`/
`SIGBUS`/`SIGILL` that Gecko's own handler converts into a channel error
instead of a crash) or of a hang monitor killing and replacing the child.  Both
were tested directly.

A bounded kernel lifecycle trace (`FERRUM_LINUX_LIFECYCLE_DIAG=1`, or the wider
`FERRUM_LINUX_IPC_DIAG=1` which arms it as a superset;
`kernel/src/linux.rs`, off by default, no gate sets it) records spawn/fork/exec/
`PR_SET_NAME` rename/exit/signal/fault-site/kill/reap and a 20 s per-process
census.  Measured on the default multi-process, level-3 launch over the full
page window (`FERRUM_FIREFOX_PAGE_IPCDIAG=1`, ~231 s of guest uptime,
`/tmp/ffx2-crash/build/firefox-window-page-bios.log`):

| Question | Measured answer |
|---|---|
| content leader pid over the whole run | **one** pid (83), first seen `t=130780` as `Web Content`, renamed `file:// Content`, still the same pid at the last census `t=230795` |
| content-process `exit` records | **none** (every `exit` record names a thread of the UI, socket, RDD or forkserver groups, or `linux-vfork`; none names a `Content` leader) |
| content-process `kill` / `kill-victim` records | **none** (only non-content groups appear) |
| content-process `reap` records | **none** — the parent never collected a dead content child, so it had nothing to notice |
| content-process `signal` / `fault-site` records | **none** |
| fault records anywhere in the window | one `SIGSEGV` (`t≈150782`) in **`WebExtensions`** (pid 33), `rip=0x7effc3e2ce45`, `#PF error=0x7` `cr2=0x0`, `libxul.so` fileoff `0x6f1de45` |
| hang monitor | `ProcessHangMon` threads exist in both the UI (`pid=79 tgid=33`) and content (`pid=99 tgid=83`) groups, both `seccomp=2 nnp=1`, but no kill or replacement followed |
| content group CPU across censuses | 3,736 → 9,718 → 9,782 → 10,907 → 10,918 → 12,112 ticks (idle-with-timeouts, matching the retracted "spinner" reading) |

That single `SIGSEGV` is the known **noise** fault, not the page-gate cause: it
is `MOZ_CRASH_UNSAFE` on the "unable to find a usable font" path
(`gfxFontGroup::GetDefaultFont`), it occurs in `WebExtensions` in **PASS** runs
as well (`tests/firefox/evidence-2026-11-25-sandbox/window-map.log`), and the
shipped binary resolves the instruction unambiguously.  `objdump` on
`compat/firefox/cache/firefox/libxul.so` (`.text` vaddr `0x33a8c80` / file
offset `0x33a7c80`, so `fileoff = vaddr - 0x1000`) puts fileoff `0x6f1de45` at
vaddr `0x6f1ee45`, the last instruction before `call abort@plt` in the function
spanning vaddr `0x6f1ea10..0x6f1ee4e` (fileoff `0x6f1da10..0x6f1de4e`, from the
`.eh_frame` FDE table — the bundle ships no symtab):

```
6f1ee36: mov 0x44de1db(%rip),%rax      # b3fd018
6f1ee3d: mov %r14,(%rax)
6f1ee40: mov $0x928,%eax
6f1ee45: mov %rax,(%r12)               <-- #PF here, %r12=0 (cr2=0)
6f1ee49: call ae8af00 <abort@plt>
```

with the format string at vaddr `0xe452e5` = `"unable to find a usable font
(%.220s)"`.  The kernel's pre-existing `[user fault]` dump independently
confirms it (`r12=0x0`, `cr2=0x0`), so this is a null store in `MOZ_CRASH`, and
it happens in the extension process, not the renderer.

Limits of this measurement, stated plainly: the trace proves *absence of
kernel-visible* delivery, exit, kill and reap.  It cannot prove the absence of
a fault that a user-mode guard page or a signal handler never surfaces to the
kernel at all (no hardware watchpoints were used), and `SIGSEGV` blocked in the
census masks shows the process's *blocked* mask, not a delivered one.  What it
does establish is the negative the investigation needed: the child that
accepted the document was **not** crashed, killed, replaced, or reaped, and the
parent had no child death to notice — so the `NS_ERROR_FAILURE` is returned by
the child's own code path, not produced by the kernel tearing the process down.

**Measured root cause (2026-11-27, `ffx2-fs`).**  The "adjacent" observation
above was the cause.  This kernel keeps `blocked` in the per-thread-group
`SigState` (`sig_owner()` redirects every thread to the leader), so a worker's
`pthread_sigmask(SIG_BLOCK, {SIGSYS})` disarms the main thread.  A
`SECCOMP_RET_TRAP` then sees SIGSYS blocked, `force_sig_info` resets the
handler to `SIG_DFL`, and the content process dies at the first trapped
`openat` instead of reaching the broker.  Run 8 (`tag=trapfix2`, kernel
`ce480718`, content pid 82, sandbox level 3):

```
ipc-ring trap pid=82 tgid=82 nr=257 data=21
lt-diag ... kind=seccomp-trap syscall=257 trap_data=21 pending=true
          blocked=false deliverable=true
ipc-diag cfail pid=82 tgid=82 comm=file:// Content nr=257 errno=38
lt-diag ... exit pid=82 tgid=82 code=0 sig=31 how=fatal-signal
```

There is no `signal-handled` line for pid 82 and no child
`nsStreamPump`/`nsPipe`; the child is killed at the open.  The census shows the
idle main thread's mask gaining SIGSYS after `ProcessHangMon`/`ProfilerChild`
start (`0xfffffffe3ffbfeff` -> `0xfffffffefffbfeff`), which is exactly the
worker's block leaking through the group mask.

The two-thread probe `tests/linux/sigmask_probe.c` reproduces it without
Firefox: the control case prints `SIGMASK-CONTROL-OK`; the worker-block case
is killed by SIGSYS (`SIGMASK-THREAD-BLOCK-FATAL`) where Linux runs the
handler.  The fix is a **per-thread blocked mask** (`blocked` moves from
`SigState` to `Task`; actions, pending and the queue stay shared), with
Linux's rule that a SIGSYS blocked in the *trapping* thread is reset to
`SIG_DFL` and is fatal, while a sibling's block is irrelevant.  The probe is
the regression gate.

Supported by: kernel `FERRUM_LINUX_IPC_DIAG=1` tracing
(`kernel/src/linux.rs`: bounded `sendmsg`/`recvmsg`/`epoll_wait`/`memfd_create`
traces, per-content syscall and clock histograms, a stalled-content fd dump,
document-`open` traces, the per-thread syscall park record, and the bounded
replacement-channel syscall ring described next; off by default), the kernel
process-lifecycle trace
(`FERRUM_LINUX_LIFECYCLE_DIAG=1`: spawn/fork/exec/`PR_SET_NAME`/exit/signal/
fault-site/kill/reap plus a 20 s per-process census, off by default; parsed by
`tests/firefox/firefox_test.py` into `report["lifecycle"]`,
`report["lifecycle_summary"]`, `report["content_pids_seen"]` and
`report["lifecycle_verdict"]` on PASS and FAIL alike),
`tests/firefox/evidence-2026-11-26/`,
`tests/firefox/evidence-2026-11-26-http-ab/` (the `file://` vs `http://` and
`separateFileUriProcess` A/B pair), and
`tests/linux/ipc_et_test.py` (`make test-linux-ipc-et`), which proves Gecko's
exact `EPOLLIN|EPOLLRDHUP|EPOLLET` AF_UNIX registration does wake correctly in
this kernel.

#### Bounded replacement-channel syscall ring

The local-page abort is a *window*, not a rate: the `file://` content child
accepts the parent's document redirect (`OnRedirectVerifyCallback aRv=0`) and
a few thousand instructions later shuts the channel down with bare
`NS_ERROR_FAILURE` (`0x80004005`).  A failure histogram cannot show that
order, so with `FERRUM_LINUX_IPC_DIAG=1` the kernel keeps the **last 48
completed syscalls** of every thread in the `file://` content group --
number, arguments 0..3, return value, `errno`, and the first 40 bytes of any
pathname argument -- and dumps it at three points: when a
`SECCOMP_RET_TRAP` filter fires in that group (the exact failure point),
when the process exits, and from the periodic blocked snapshot if the group
moved within the last 5 s.  Path capture is a read-only peek that never
faults a page in, so the diagnostic cannot change the behavior it observes.

This is what names the failing resource rather than just its errno.  The
trap dump is bounded to 64 dumps of 24 rows so a frequently-trapping process
cannot stall the serial log; the exit dump prints all 48 rows.  Off by
default; `moz-launch --ferrum-ipcdiag` sets it and nothing else does.

Evidence: `kernel/src/linux.rs` (`IpcRingRow`, `ipc_ring_record`,
`ipc_ring_dump_n`, `ipc_ring_dump_trap`), `tests/firefox/firefox_test.py`
(`FERRUM_FIREFOX_PAGE_IPCDIAG`).

Evidence: `compat/firefox/stage-profile.py`, `compat/firefox/make_image.py`,
`tests/firefox/firefox_test.py` (`nss` stage, `host_firefox_nss_proof`),
`tests/firefox/evidence-2026-11-23-nss.txt`,
`tests/firefox/evidence-2026-11-23.txt`,
`tests/firefox/evidence-2026-11-25-sandbox/` and
`tests/firefox/evidence-2026-11-26/`.

### Firefox launcher

The Mozilla wrapper `firefox` is an `ET_EXEC` at `0x200000`, below the Linux
main-image window that starts at `0x400000`.  Running it through the shell
prints `linux: spawn error -8`; the harness reports this as BLOCKED, not a
browser failure.  `firefox-bin` is the real browser PIE and the only launcher
used for the version/headless stages.

Evidence: `tests/firefox/firefox_test.py` (`wrapper` stage),
`tests/firefox/README.md`.

## GTK3 and GTK4

### What runs

`tests/gtk/` builds real GTK3 and GTK4 C programs against the host
`libgtk-3-dev`/`libgtk-4-dev` packages, plus a small static Linux-ABI launcher
that sets the environment and `execve`s the real ELF.  A shared XKB keymap
(`tests/gtk/fixtures/us.xkb`, 64,756 bytes) is staged at
`/disk/share/xkb/us.xkb`.  The compositor is the **shipped**
`user/wayland` binary, staged as `/disk/bin/wayland-shipped`; no fixture
compositor patch or malloc workaround is used.

The guest is q35 with virtio-gpu at 1280x800.  GTK3 creates a 480x240
undecorated toplevel with a cairo drawing area; GTK4 creates the same with a
cairo GSK renderer.  Both use the Wayland backend, not X11:
`GDK_BACKEND=wayland`, `GDK_GL=disable`, `GSK_RENDERER=cairo`,
`DBUS_SESSION_BUS_ADDRESS=disabled:` and `LANG=C`.

The PASS criteria include:

* `WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size=64756` and a per-client
  `WAYLAND-KEYMAP ... format=1 size=64756`;
* `GTK3-INIT-OK ... type=GdkWaylandDisplay`, `GTK3-MAP-OK 480x240`,
  `GTK3-DRAW-OK`, a `WAYLAND-COMMIT ... 480x240` and `GTK3-MAIN-EXIT`;
* `GTK4-INIT-OK`, `GTK4-MAP-OK`, `GTK4-DRAW-OK`, `GTK4-MAIN-EXIT`, and a
  `wl_data_device_manager version=3` bind;
* QMP screenshot pixels: the red/green/blue cairo bands and magenta centre
  square at the window origin reported by `WAYLAND-MAP`;
* rejection of the old blocker strings (`pool resize beyond mapping`,
  `ack_configure serial mismatch`, GTK4 missing required interfaces, any
  `WAYLAND-ERROR`).

Both BIOS and UEFI phases are required.  The optional host baseline is skipped
when `/disk/share/xkb/us.xkb` is absent or `/dev/dri/card0` is writable; the
guest runs are the authoritative evidence.  The recorded result reports PASS
for GTK3 and GTK4 on both firmwares.

### Why the compositor is sufficient

The shipped compositor provides `wl_shm_pool.resize` (retained pool fd, remap,
bounds checks), `wl_data_device_manager` v3, real XKB_V1 keymap delivery and
bounded multi-serial `xdg_surface.ack_configure`.  GTK3's cairo path only needs
`wl_shm`, xdg-shell and those globals; no EGL/GBM/GL is required for this
window.  GTK4 binds the data-device manager to satisfy its required-global
check; the GTK probes do not exchange clipboard payloads.

`xdg_wm_base` is advertised at **v5**: `xdg_toplevel.configure_bounds` (v4)
states the floating work area before a floating configure,
`xdg_toplevel.wm_capabilities` (v5) advertises window-menu/maximize/fullscreen
before the first configure, the v3 positioner requests are accepted,
`xdg_popup.reposition` emits `repositioned`, and mapped surfaces receive
`wl_surface.enter`/`leave` for each bound `wl_output`.  Floating windows are
still configured `0,0` ("client chooses") so a toolkit's own base size wins;
a window that commits larger than the work area is then given one real
work-area configure.  This is protocol completeness, not a rendering or
GTK-desktop parity claim.

### Limits

The proven window is 480x240 on a 1280x800 scanout.  There is no resize,
maximize, popup, subsurface, clipboard/DnD payload, IME, cursor-plane,
multi-output or GPU path claim.  No key event is injected into the GTK window;
only seat binding and XKB_V1 delivery are exercised.  There is no X11/XWayland,
Broadway server, D-Bus session, logind or portal.  The launcher can select
`x11`/`broadway` for diagnostics, but those servers do not exist in the image.
The GTK window does not change the Firefox/WebKit verdict.

Evidence: `tests/gtk/gtk_test.py`, `tests/gtk/gtk3_hello.c`,
`tests/gtk/gtk4_hello.c`, `tests/gtk/gtk_launch.c`, `tests/gtk/README.md`,
`user/wayland/compositor.rs`, `make test-gtk`.

## WebKitGTK / WebKit2

WebKitGTK is **not attempted** on FerrumOS; the only evidence is host
inspection of the installed Ubuntu library.

| Host measurement | Value |
|---|---|
| `libwebkit2gtk-4.1.so.0.21.10` | 94,901,008 bytes (about 91 MiB) |
| Direct `DT_NEEDED` entries | 64 |
| Process model | separate `WebKitWebProcess`, `WebKitNetworkProcess` and `WebKitGPUProcess` processes |
| Direct dependencies include | GTK3/GDK3, libsoup-3.0, JavaScriptCore, libgbm, libdrm, libepoxy, libwayland-server/egl, libseccomp, libsecret, GStreamer, ICU, libxml2, SQLite, libsystemd |

FerrumOS has the GTK3 window prerequisite on the shipped compositor, but
WebKit's normal configuration needs substantially more:

* a browser-scale multi-process spawn/IPC path and broader `clone3`
  field/namespace coverage (`set_tid`, `cgroup`, namespace flags);
* user and network namespaces plus a working sandbox; this tree has mount/UTS/
  PID/IPC namespaces and no user/net namespace, and `bpf(2)` is a bounded
  array/hash-map + socket-filter subset rather than full Linux BPF;
* EGL/GBM or a proven software GL path; this tree has DRM/KMS and a bounded
  virgl 3D bring-up but no EGL/GBM/GLES, Vulkan WSI or GPU Vulkan ICD;
* a session D-Bus, logind and portals (or a documented unsandboxed
  configuration); the native D-Bus broker is not a GLib session bus;
* a writable profile/cache large enough for the WebKit network/graphics
  processes and `/proc`/`/sys` content they expect.

No WebKit binary is injected, started or tested by any target in this tree.
The 91 MiB image and 64 `DT_NEEDED` entries are host facts, not a FerrumOS
result.

Evidence: host `readelf -d`/`stat` of the installed library; absence of a
WebKit test under `tests/`; `kernel/src/linux.rs` (namespace support and the
bounded `bpf(2)` subset in `kernel/src/bpf.rs`); `kernel/src/drm.rs` (no GBM/EGL/GLES/Vulkan); `docs/GRAPHICS.md`.

## QuickJS through the Linux ABI

`compat/quickjs/build-qjs-static.sh` builds QuickJS 2024-01-13 as a static
glibc `qjs`.  The recorded binary is 2,272,856 bytes, stripped, statically
linked.  `tests/javascript/qjs_test.py` builds it on demand, verifies it on the
host, injects it into a temporary FFS2 image, boots BIOS and runs:

```text
linux /disk/bin/qjs /disk/modern.js
linux /disk/bin/qjs -e print(1+2)
```

PASS requires the deterministic ES2020 lines (classes, arrows, templates,
destructuring, spread, Map/Set, a 16 MiB typed array, BigInt, RegExp, JSON,
optional/nullish, generators, promise microtasks), the final
`QJS-ES2020-OK`, `3` for `-e print(1+2)`, and exit status 0.  The 16 MiB
`ArrayBuffer` proves glibc `mmap` reaches the high arena outside the 4..16 MiB
low window.  The kernel shell forwards the `-e` word without POSIX quotes.

Limits: QuickJS has no `Intl`, no TLS/net stack and no DOM.  This is a Linux
ABI process, not the in-tree browser; embedding it in `/bin/browser` would need
native malloc/math/time shims and a DOM/event-loop binding layer.  There is no
`make` target for this test; run the Python script after `make`.

Evidence: `tests/javascript/qjs_test.py`, `tests/javascript/modern.js`,
`compat/quickjs/README.md`, `compat/quickjs/build-qjs-static.sh`.

## Boa as a Linux binary

`compat/boa/` builds `boa_engine` 0.21.1 as a static non-PIE glibc ELF at
`0x400000`.  The recorded size is 4,117,152 bytes (an 8 MiB shell read cap and
the 12 MiB low window both accommodate it).  `tests/javascript/boa_test.py`
checks static linkage, runs `-e 1+2` and `modern.js` on the host, injects the
binary into FFS2, boots BIOS and runs it with no arguments (the program's
documented form evaluates `/disk/modern.js`).

PASS requires `BOA-ES2024-OK` after the ES2022/ES2023/ES2024 probe: class
fields, private fields, static blocks, arrows, templates, destructuring, spread,
optional chaining, nullish coalescing, `.at`, `Object.hasOwn`, Map/Set, BigInt,
RegExp, JSON, generators, async/await and promise combinators.  This is the
listed ES2024 probe, not a full-conformance claim, and it is a Linux-ABI
runtime, not a browser and not the native no_std Boa in `/disk/bin/js`.

Evidence: `compat/boa/README.md`, `compat/boa/src/main.rs`,
`tests/javascript/boa_test.py`, `compat/boa/modern.js`.

## Blitz reference renderer

`third_party/blitz` pins dioxuslabs/blitz commit
`165d698c31d00b9614664dddfbb865ff030948b3` (`0.3.0-beta.4`, 2026-11-22) and
builds a headless HTML/CSS renderer: `blitz-html` (html5ever), `blitz-dom`
(Stylo/Taffy/Parley), `blitz-paint` and `anyrender_vello_cpu` (CPU Vello).
The build excludes `blitz-shell`, winit, wgpu, `blitz-net`/reqwest and any
JavaScript layer.  A single embedded DejaVu Sans face avoids fontconfig.

The guest path is a small dynamically linked glibc launcher that
`dlopen`s `/disk/lib/libblitz_ferrum.so` and calls `blitz_render_file`.  The
shared object's PT_LOAD span exceeds the 4..16 MiB low window, so ld.so's high
arena is required.  `make test-blitz-host` renders `tests/blitz/fixture.html` at
640x480 and checks fixture colours/text ink; `make test-blitz` (BIOS) and
`make test-blitz-uefi` render the same file inside FerrumOS, extract
`/blitz/out.ppm` and require it to be byte-identical to the host PPM.

The test's PASS condition is that the BIOS and UEFI guest PPM is byte-identical
to the host render.  Blitz remains a **reference renderer only**: no window,
input, GPU, network/TLS, JavaScript, DOM APIs, system fonts, interaction or
sandbox.  It is not part of
the OS image, not linked into `/bin/browser`, and the first build fetches a
large pinned dependency graph, so the target is outside `make test`.

Evidence: `third_party/blitz/PIN`, `third_party/blitz/proto/Cargo.toml`,
`third_party/blitz/proto/src/lib.rs`, `third_party/blitz/launcher.c`,
`tests/blitz/host_test.py`, `tests/blitz/guest_test.py`, `tests/blitz/README.md`,
`make test-blitz*`.

## External stack prerequisites and current gaps

| Capability | State | Consequence |
|---|---|---|
| glibc, PIE/ET_DYN, `ld.so`, staged host closures | implemented and exercised by Firefox/GTK/Blitz | dynamic Linux binaries work when their closure is staged |
| file-backed `mmap`, high arena, demand paging | implemented | large `libxul`/Blitz mappings load; page-cache capacity remains bounded |
| pthreads, futex, TLS | implemented | GTK/glibc threading works; `make test-threads` |
| x86-64-v4 static glibc (2.40+) | implemented: XCR0 bits 5..7 and a 4 KiB XSAVE image when CPUID advertises AVX-512 | QEMU 8.2 TCG does not advertise AVX-512, so the in-guest probe prints `AVX512-SKIP`; an AVX-512 host runs `tests/linux/glibc_modern_probe.c` end to end |
| AF_UNIX/SCM_RIGHTS/memfd/epoll/eventfd/timerfd | implemented | Wayland and GTK event loops work |
| Wayland `wl_shm`/xdg-shell client | implemented | GTK3/GTK4 windows; not a full desktop for Firefox |
| X11/XWayland or Broadway server | Xwayland 24.1.6 rootless (M1) with a real Xlib probe/xeyes; Broadway absent | `GDK_BACKEND=x11` can connect to `:0`; `broadway` cannot |
| D-Bus session/logind/portals | not implemented (native broker only) | GTK runs with the bus disabled; Firefox desktop integration blocked |
| EGL/GBM/GLES, Vulkan WSI | not implemented | GTK cairo software path only; WebKit/Firefox GPU paths blocked |
| DRM/KMS + virtio-gpu | implemented | 1280x800 scanout and dumb buffers |
| fontconfig/freetype/DejaVu | system fonts shipped in the default FFS2 image and Firefox/GTK builders | GTK/Pango/Firefox can resolve the advertised families; the native browser still uses the bitmap face, with no shaping/CJK/emoji claim |
| user/network namespaces | not implemented | Firefox level 4/chroot helper and WebKit namespace sandboxes cannot be reproduced |
| classic-BPF seccomp, no-new-privs, bounded eBPF | implemented subset | array/hash maps, verifier, SOCKET_FILTER + PROG_TEST_RUN + UDP `SO_ATTACH_BPF`; no JIT/BTF/map-in-map/per-CPU/tracing/cgroup attach |
| `/proc`, `/sys`, netlink | bounded subsets | not a complete Linux procfs/sysfs for a browser |
| Firefox content sandbox | Linux level 3 (seccomp-bpf + broker) in the about:blank Wayland window; content-process leader `Seccomp: 2`, `NoNewPrivs: 1` | not a page-render or production-parity claim; the e10s page gate is red (the green page render is the single-process diagnostic path) |
| Firefox GPU sandbox/process | disabled (no GPU process/EGL) | separate concession, never content-sandbox parity |

A static glibc built for x86-64-v4 (CachyOS/Arch glibc 2.44 was the
reproduction) executed EVEX/ZMM instructions in `_dl_aux_init` before `main`;
FerrumOS enabled only XCR0 bits 0..2, so the process took `#UD` and appeared to
exit 0 silently.  The kernel now enables the AVX-512 opmask/ZMM state when the
CPU reports it and keeps a 4 KiB per-task XSAVE image.  The raw ZMM probe
distinguishes `AVX512-OK` from `AVX512-SKIP` (no AVX-512 on QEMU 8.2 TCG) and
`AVX512-FAIL` (CPU supports it but the kernel did not enable the state); the
end-to-end modern-glibc probe is `tests/linux/glibc_modern_probe.c`.  On the
Zen 4 KVM host with glibc 2.44 the new kernel reported `AVX512-OK zmm=0
xcr0=0xe7` and the static glibc binary printed `GLIBC-MODERN-OK static`; the
pre-fix kernel printed no program output and reported `linux: pid 3 exited
(0)`, the silent-startup failure.

The Vulkan V0 probe (`compat/vulkan`, `make test-vulkan`) is a Linux-ABI
loader/ICD enumeration path, not an EGL/GBM/Vulkan stack for GTK, Firefox,
WebKit or the in-tree browser. The V1 compute probe completes both checked
64/32-word dispatches and prints `VK-COMPUTE-PASS`, but Mesa 26.2.4 lavapipe
then faults in `libvulkan_lvp.so` during object teardown at file offset
`0x1497df` (`mov rax,[rsi+0x18]`) with a deterministic bogus
`rsi=0x439f6e4fa567f49e`. It reproduces with TCG, KVM, AVX/AVX-512 disabled,
`LP_NUM_THREADS=0` and `vkFreeMemory` skipped. That is a known teardown
blocker, not a compute/Vulkan-runtime pass; `make test-vulkan-compute` remains
red.

Evidence: `docs/LINUX_ABI.md`, `docs/GRAPHICS.md`, `docs/NETWORKING.md`,
`docs/DESKTOP.md`, `kernel/src/linux.rs`, `user/wayland/compositor.rs`,
`tests/gtk/gtk_test.py`.

## Proven versus not proven

| Claim | Verdict | Evidence |
|---|---|---|
| Real Firefox 160.0.1 `--version` exits 0 | Proven on BIOS+virtio-blk+FFS2 in recorded evidence; backend-dependent otherwise | `tests/firefox/evidence-2026-11-23.txt` |
| Firefox renders a local page or writes a guest PNG | **Guest-proven for local files**: headless three-colour screenshot and the non-headless `window-page` QMP stage; no network page | `tests/firefox/firefox_test.py`, `tests/firefox/evidence-2026-11-25/` |
| Firefox opens/writes the seeded NSS DB | **Host-proven** | `tests/firefox/evidence-2026-11-23-nss.txt` |
| Guest Firefox opens the NSS DB | **Guest-proven 2026-11-30**: mutual-TLS client cert + QMP page pixels | `tests/firefox/evidence-2026-11-30-audio-nss/` |
| GTK3/GTK4 map, draw and commit a window | Proven in the recorded BIOS/UEFI runs | `tests/gtk/README.md`, `make test-gtk` |
| X11 or Broadway GTK window | **Not present** | no X/Broadway server in tree |
| WebKitGTK runs | **Not attempted** | no test, host inspection only |
| QuickJS ES2020 through the Linux ABI | Proven by the guest harness | `tests/javascript/qjs_test.py` |
| Boa ES2024 through the Linux ABI | Proven by the guest harness | `tests/javascript/boa_test.py` |
| Blitz host/guest PPM byte-identical | The test's PASS condition; asserted by `guest_test.py` | `tests/blitz/guest_test.py` |
| Firefox/Zen are supported browsers | **No** | `README.md`, `AGENTS.md` |

## Test target map

| Command | What it runs |
|---|---|
| `make test-firefox` | BIOS+UEFI Firefox stages; exits 2 without the cached bundle; version/NSS/headless/page rules above |
| `make test-firefox-window` / `make test-firefox-window-page` | non-headless Firefox on the shipped Wayland compositor: blank `about:blank` toplevel, or the local RGB/white/text page fixture; BIOS QMP proof |
| `make test-gtk` | GTK3+GTK4 on the shipped compositor, BIOS+UEFI, QMP pixels |
| `make test-blitz-host` / `make test-blitz` / `make test-blitz-uefi` | host, BIOS and UEFI Blitz renders; guest PPM byte-identical |
| `python3 tests/javascript/qjs_test.py` | QuickJS static glibc, ES2020, guest exit 0 |
| `python3 tests/javascript/boa_test.py` | Boa 0.21.1 static glibc, ES2024, guest exit 0 |
| `make test-linux` / `make test-threads` | Linux ABI loader/syscall/IPC baseline; glibc pthreads/clone/futex/TLS |
| `make test-nativejs` | native no_std Boa runtime (not this document's Linux binary) |
| `make test-dom` | Boa DOM dump rendered by the in-tree browser |
| `make test-vulkan` | Vulkan loader/ICD enumeration probe, not a browser stack |

## Non-claims

* Firefox and Zen are not supported browsers; one `--version` backend and a
  host-opened NSS store are not a browser port.
* No Firefox network/HTTP(S) page render inside the window, remote content,
  certificate/trust decision, tab, cookie, media, WebRender GPU path or site
  compatibility is claimed.  The proven local page is
  `tests/firefox/window-page.html` only.
* No GTK desktop, X11, XWayland, Broadway, D-Bus session, logind, portal,
  clipboard/DnD payload, IME, accessibility, resize or GPU claim; no WebKitGTK
  execution, WebKit sandbox, EGL/GBM/GLES or Vulkan WSI.
* QuickJS and Boa are Linux-ABI processes, not embedded engines and not the
  in-tree browser; neither provides a DOM by itself.
* Blitz is a headless Linux-ABI reference renderer, not a browser and not part
  of `/bin/browser`.
* All guest timings and passes are from QEMU TCG; no physical-hardware
  validation is claimed.
