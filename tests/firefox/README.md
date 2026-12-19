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
compat/firefox/build-libavcodec.sh      # pinned FFmpeg 7.1 -> stage/ffmpeg
```

`stage/lib` is the host `ldd libxul.so` closure (89 libraries).  `stage/lib64`
contains `ld-linux-x86-64.so.2`.  `stage/manifest.json` records the tarball
size/hash, bundle file count/bytes, interpreter hash and every library's
size/hash.  `stage/` and `cache/` are git-ignored.

`stage/ffmpeg` contains the real upstream FFmpeg 7.1 DSOs Firefox's media
utility process dlopens (`libavcodec.so.61`, `libavutil.so.59`,
`libswresample.so.5`).  Firefox 160 accepts libavcodec majors 53..63 but the
media child may read only `/disk/firefox`, `/disk/lib` and `/disk/lib64`, so
the host `/usr/lib/libavcodec.so.60` is not usable.  The build script pins
`ffmpeg-7.1.tar.xz` SHA-256
`40973d44970dbc83ef302b0609f2e74982be2d85916dd2ee7472d30678a7abe6`, disables
libdrm/VA-API/VDPAU/Vulkan and external autodetection, and records the three
DSO hashes in `stage/ffmpeg/manifest.json`.  `tests/firefox/evidence-2026-11-30-audio-nss/ffmpeg-link-host.log`
shows Firefox loading `/tmp/fflibs/libavcodec.so.61` on the host; the guest
serial shows the same candidate being loaded from `/disk/lib`.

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
python3 tests/firefox/firefox_test.py --mode bios --stage window --timeout 1800
python3 tests/firefox/firefox_test.py --mode bios --stage window-page --timeout 1800
python3 tests/firefox/firefox_test.py --mode both --stage all
```

## Non-headless Wayland window (M1, 2026-11-24)

**Status: PASS** on q35 BIOS + virtio-gpu + virtio-tablet under QEMU TCG.
The real Firefox 160.0.1 process connected to the shipped compositor and
mapped a blank `xdg_toplevel`; QMP scanout pixels exist inside the mapped
rectangle.  This is **not** a page-render, network, input, NSS-trust, Zen,
GTK-desktop or GPU claim.

### Content sandbox (2026-11-25)

The non-headless `about:blank` window now runs e10s with
`security.sandbox.content.level=3`.  `moz-launch` does not set
`MOZ_DISABLE_CONTENT_SANDBOX` or `MOZ_FORCE_DISABLE_E10S`; the harness reads the
live content process's `/proc/<pid>/status` and requires `Seccomp: 2` plus
`NoNewPrivs: 1`, and records the `MOZ_SANDBOX_LOGGING` policy/tsync lines.  The
committed frame has 58 sandboxed tasks and a QMP 1280x800 toplevel.  The local
`file:///disk/window-page.html` stage still launches
`moz-launch --ferrum-singleprocess` because e10s content paint is not working;
that stage explicitly makes no sandbox claim.  GPU sandbox/process remain
disabled.  QEMU TCG only; this is not network/TLS/NSS/Zen/GPU parity.

**Merged-main status (2026-11-25): PASS.** `make test-firefox-window` on the
merged auth/browser/network/fork main (kernel 13,716,064 B) mapped the real
Firefox toplevel: 1280x800 scanout, `title="Mozilla Firefox"`,
`app_id="firefox"`, surface 41 at (16,48) 1128x861; lower 60% near-white
95.38%, top chrome non-white 21.98%, outside-rectangle non-white 100%, no
headless banner, X11 fallback, `WAYLAND-ERROR` or shm failure. This stage is
still a blank `about:blank` window; the opt-in `window-page` stage below adds
proof of a local fixture page inside the same kind of toplevel. Neither stage
is a network/TLS, NSS trust, input, Zen, GTK-desktop, GPU or physical-hardware
claim.

Fresh merged-main evidence is committed under
`tests/firefox/evidence-2026-11-25/`:

| File | sha256 |
|---|---|
| `window-map.png` (1280x800) | `2ce58979f65e289064e8764e4c4c6094460414366612cedf0a5ab72dd22060ff` |
| `window-map.log` | `82a17d05e2296ea5fe777ee05134d02e6c3dafa9c16f2825d72a64e9a94557d8` |
| `window-map.json` | `f7e4e27c7f30dddd29707d1271f1e2f8b11a23878bf1b1383be5485e8bae5bbc` |

Exact evidence command (BIOS-only; `QEMU_SLOTS=1`, private work dirs):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 QEMU_SLOT_DIR=/tmp/ferrum-fw-slots TEST_TMPDIR=/dev/shm \
  python3 tests/firefox/firefox_test.py --mode bios --stage window \
    --rebuild-image --timeout 1800 \
    --window-image build/firefox-window-bios.img \
    --evidence-dir tests/firefox/evidence-2026-11-24
```

The convenience target runs the same stage without `--rebuild-image`:

```sh
QEMU_SLOTS=1 make test-firefox-window
# optional: FIREFOX_WINDOW_EVIDENCE=tests/firefox/evidence-2026-11-24
```

The opt-in local-page extension keeps the blank stage as the default:

```sh
QEMU_SLOTS=1 make test-firefox-window-page
# optional: FIREFOX_WINDOW_PAGE_EVIDENCE=tests/firefox/evidence-2026-11-25
```

`make test-firefox-window` is separate from `make test-firefox` (which remains
the headless gate) and is not part of `make test`.  UEFI is not attempted in
M1; the stage exits 2 if `--mode uefi` is requested.

The default is TCG with `-display none`, suitable for CI.  A host with
`/dev/kvm` and a display can opt into a faster, visible run without changing
the QMP assertions:

```sh
FERRUM_FIREFOX_ACCEL=kvm FERRUM_FIREFOX_CPU=host \
FERRUM_FIREFOX_DISPLAY=gtk make test-firefox-window
```

The display backend only shows the guest; the PASS rule still uses QMP
scanout, Wayland markers and the no-headless/no-X11 checks.  This option was
added but not yet exercised on the current host.

### What the harness does

1. Builds `build/firefox-window-bios.img` with `compat/firefox/make_image.py`
   plus window-only extras (`tests/firefox/window_image.py`).  The default
   headless image builder is not modified.  A stamp reuses the 2 GiB image
   when inputs are unchanged.
2. Boots a **sparse copy** of the image (q35, `virtio-gpu-pci`,
   `virtio-tablet-pci`, `-vga none`, `-display none`, 2 GiB, 1 vCPU) so the
   built image stays pristine and its recorded hash is reproducible.
3. Starts `/disk/bin/wayland-shipped --socket /run/wayland-0`.
4. Launches Firefox through `/disk/bin/moz-launch`, a static Linux-ABI
   launcher whose path deliberately does **not** contain `firefox`.  The
   kernel's `firefox_env()` matches that substring and injects
   `MOZ_HEADLESS=1`; `/bin/moz-launch` instead sets:
   `GDK_BACKEND=wayland`, `WAYLAND_DISPLAY=/run/wayland-0`,
   `XDG_SESSION_TYPE=wayland`, `MOZ_ENABLE_WAYLAND=1`,
   `XDG_RUNTIME_DIR=/tmp/xdg`, `HOME=/tmp/home`, the fontconfig/xkb/glib
   paths, and unsets `MOZ_HEADLESS`, `DISPLAY`, `MOZ_DEFAULT_PREFS` and
   `MOZ_X11_EGL`.  It then `execv`s
   `/disk/firefox/firefox-bin --no-remote --profile
   /disk/firefox-profile/default about:blank`.  The `window-page` stage passes
   `file:///disk/window-page.html` instead; the launcher is otherwise
   identical.  No `--headless` argument is used in either stage.
5. Waits for the actual compositor markers, then takes a QMP `screendump`,
   checks the mapped rectangle, and saves PNG/serial/JSON evidence.

### Window image extras (why they are required)

| Guest path | Source | Purpose |
|---|---|---|
| `/bin/wayland-shipped` | `build/diskbin/wayland` | shipped compositor |
| `/bin/moz-launch` | `tests/firefox/moz_launch.c` | static Linux launcher; bypasses `firefox_env()` headless injection |
| `/window-page.html` | `tests/firefox/window-page.html` | opt-in window-page fixture: white band, black text, three large colour blocks |
| `/share/xkb/us.xkb` | `tests/gtk/fixtures/us.xkb` | compositor's 64,756-byte XKB_V1 keymap |
| `/share/X11/xkb/**` | host `xkb-data` | GTK3 default keymap before the compositor keymap |
| `/share/glib-2.0/schemas/gschemas.compiled` | host | GTK/GLib settings |
| `/share/mime/**` | host `shared-mime-info` | **required**: gdk-pixbuf is built with `GDK_PIXBUF_USE_GIO_MIME`; without the mime DB even the built-in PNG loader is not selected and GTK aborts on `image-missing.png` |
| `/lib/gconv/**` | host glibc | GLib/GTK conversion path |
| `/firefox-profile/default/user.js` | staged profile copy + `tests/firefox/window-prefs.js` | software WebRender, deterministic startup and the first-run modal bypasses; see below |

`window_image.py` copies `compat/firefox/stage/profile` to
`build/firefox-window-profile/` and appends the window prefs there.  It never
edits the shared staged profile.

Firefox 160 opens a first-run **Terms of Use / data-reporting window-modal
dialog** (`#window-modal-dialog`, default `termsofuse.bypassNotification=false`).
Its subdialog content does not paint on the M1 compositor, so after the first
page load only the dialog's 50% black backdrop remains over the page and the
whole window is dimmed.  The disposable test profile therefore sets the same
bypasses Firefox's own remote test harness uses (`termsofuse.*` and
`datareporting.policy.*`); this changes no page content and no browser feature
under test.

### Proven serial markers (this evidence)

```text
MOZ-LAUNCH-ENV GDK_BACKEND=wayland WAYLAND_DISPLAY=/run/wayland-0 MOZ_ENABLE_WAYLAND=1 MOZ_HEADLESS=unset MOZ_DEFAULT_PREFS=unset
WAYLAND-READY socket=/run/wayland-0 mode=1280x800 drm=1 keyboard=1 pointer=1 touch=0
WAYLAND-KEYMAP-FILE path=/disk/share/xkb/us.xkb size=64756
WAYLAND-BIND client=0 ... interface=wl_compositor version=4 ...
WAYLAND-BIND client=0 ... interface=wl_shm version=1 ...
WAYLAND-BIND client=0 ... interface=wl_seat version=5 ...
WAYLAND-BIND client=0 ... interface=wl_output version=3 ...
WAYLAND-BIND client=0 ... interface=xdg_wm_base version=1 ...
WAYLAND-SEAT client=0 caps=3 pointer=true keyboard=true touch=false
WAYLAND-OUTPUT client=0 mode=1280x800
WAYLAND-KEYMAP client=0 format=1 size=64756 fd=8
WAYLAND-TOPLEVEL client=0 id=49 surface=41 x=16 y=48
WAYLAND-TITLE client=0 id=49 title="Mozilla Firefox"
WAYLAND-APPID client=0 id=49 app_id="firefox"
WAYLAND-CONFIGURE client=0 toplevel=49 xdg=48 serial=17 0x0 states=[]
WAYLAND-ACK client=0 xdg=48 serial=17
WAYLAND-COMMIT client=0 surface=41 buffer=59 1128x861 attach=0,0 pos=16,48 z=2 serial=20
WAYLAND-MAP client=0 surface=41 x=16 y=48 w=1128 h=861 scale=1
```

Any of these is a hard FAIL, even if a later marker appears:
`*** You are running in headless mode.`, `MOZ_HEADLESS=1`,
`Error: Failed to open Wayland display, fallback to X11.`, `WAYLAND-ERROR`,
`WaylandShmPool: Unable to allocate shared memory`,
`Failed to create wl_buffer`, `MOZ_CRASH`, `SIGSEGV`, `SIGABRT`,
`MOZ-LAUNCH-EXEC-FAIL`, `MOZ-LAUNCH-ENV-FAIL`, `$MOZ_DEFAULT_PREFS`.
The harness also fails if the Firefox PID exits before the screenshot.

### QMP PASS rule

The output is 1280x800.  The largest mapped Firefox toplevel is 1128x861 at
16,48, clipped to 1128x752 visible pixels (Firefox's requested size exceeds
the output height; the compositor clips it).  PASS requires:

* a real `xdg_toplevel` titled `Mozilla Firefox` with `app_id=firefox`;
* a `WAYLAND-COMMIT`/`WAYLAND-MAP` for that surface, at least 640x480;
* lower 60% of the **visible** rectangle is >80% near-white
  (R,G,B >= 235) — this run: **95.39%**;
* non-white Firefox chrome in the top 20% — this run: **21.98%**;
* if at least 5% of the scanout is outside the rectangle, >1% of that outside
  area is non-white — this run: **100%** of 175,744 outside pixels;
* both the compositor and Firefox are still alive at screenshot time.

A white full frame with no mapped rectangle cannot pass: the toplevel, commit,
map and chrome checks are all required.  A headless screenshot cannot pass:
the stage never passes `--headless`, and a headless Firefox does not create the
Wayland connection/toplevel.

### Committed evidence

`tests/firefox/evidence-2026-11-24/window-map.{log,json,png}`:

| file | bytes | sha256 |
|---|---:|---|
| `window-map.log` | 14,043 | `95f18de568342eb5cc0bcf1bddd7687c43bebe1bb8dcc3bc9fd40f3311024901` |
| `window-map.json` | 6,666 | `a98b9366ecf22959a9eea269fe710cc623f0f13492d644557ec47b51a8f0449c` |
| `window-map.png` (1280x800) | 17,005 | `dc574da05f73b610ab19bf0bba7ed53ca903d852374e191de019a8db4e5a8b37` |
| `build/firefox-window-bios.img` | 2,147,483,648 (sparse) | `4229eb857e8097049c2479639adc2ce545991093fc5a53a68cbf0c62b1b66c2f` |

The JSON records `boot_image_sha256` equal to the source image hash (the
harness boots a sparse copy).  The serial transcript contains the full command,
the profile `user.js` marker and compositor markers; the QMP pixel result is
in `window-map.json` and `window-map.png`.

### Local page inside the window (window-page, opt-in)

**Status: FAIL under e10s on current main (measured 2026-11-26); the page
itself renders.**  The 2026-11-25 PASS below was taken when the kernel forced
`MOZ_DISABLE_CONTENT_SANDBOX=1` + `MOZ_FORCE_DISABLE_E10S=1` for every Firefox
launch, i.e. in-process; its log contains no `Sandbox:` lines, no
`[Child ...]` lines and no content process.  It therefore does not prove the
current gate, which runs the default sandboxed multi-process launch.

Same image, same kernel, same fixture, four launches:

| Launch | Result |
|---|---|
| default (e10s + level-3 content sandbox) — the gate | **FAIL**: 0 red / 0 green / 0 blue px |
| e10s, sandbox disabled (`FERRUM_FIREFOX_PAGE_NOSANDBOX=1`) | **FAIL**: 0/0/0 px |
| text-free fixture under e10s (`FERRUM_FIREFOX_PAGE_MINIMAL=1`) | **FAIL**: 0/0/0 px |
| single-process (`FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1`, diagnostic) | **PASS**: 18.07 / 18.01 / 18.07 %, 20,386 text px |

#### The same fixture over `http://` also paints 0 px (2026-11-26)

The obvious "is it peculiar to `file://`?" split — Firefox gives top-level
`file://` its own `file:// Content` remote type, while an `http://` page uses
the normal `Web Content` type and a different broker read path — is ruled out
by measurement.  The identical fixture bytes were served from the host and
loaded over the guest's e1000 NIC:

```sh
cd tests/firefox && python3 -m http.server 8765 --bind 0.0.0.0 &
FERRUM_FIREFOX_PAGE_URL=http://10.0.2.2:8765/window-page.html \
  python3 tests/firefox/firefox_test.py --mode bios --stage window-page --timeout 1800
```

`FERRUM_FIREFOX_PAGE_URL` (documented in `firefox_test.py`) replaces the page
URL; the window stage then attaches `-nic user,model=e1000` and the guest's
normal boot DHCP/static `10.0.2.15/24` path reaches slirp's `10.0.2.2`.  The
host access log records the guest's `GET /window-page.html 200` during the run,
so this is not a silent network failure.  Result on the same image/kernel:

| Launch (identical default profile) | Content process | Red / green / blue | Result |
|---|---|---|---|
| `file:///disk/window-page.html` | `file:// Content`, `Seccomp: 2`, `NoNewPrivs: 1` | 0 / 0 / 0 px (near-white 90.78%, 67,433 dark text px) | **FAIL** |
| `http://10.0.2.2:8765/window-page.html` | `Web Content`, `Seccomp: 2`, `NoNewPrivs: 1` | 0 / 0 / 0 px (near-white 91.6%, 64,583 dark text px) | **FAIL** |

Both runs show the **same GFX signature** as the earlier `file://` runs: every
document load commits, the content process logs `PresShell::Paint, first paint`
and `Completed transaction id 1`, and the parent's `WebRenderBridgeParent`
receives `RecvSetDisplayList` for the non-root content pipeline
(`PipelineId 1500000000 root 0`) but never calls `CompositeToTarget` /
`MaybeGenerateFrame` for it — only for the chrome pipeline.  `no fonts` and the
`libxul.so` `#PF` are present in both and are therefore not discriminators.

`browser.tabs.remote.separateFileUriProcess=false` was also tested on the
original `file://` URL (via `FERRUM_FIREFOX_WINDOW_EXTRA_PREFS`) to force the
document into the normal `web` content process: it **also paints 0/0/0 px**,
with the same `Web Content` / `Seccomp: 2` / `NoNewPrivs: 1` process and the
same GFX handoff point.  So the dedicated `file://` remote type, its broker
read policy and the `file://` network layer are all exonerated.

Committed evidence for this A/B: `tests/firefox/evidence-2026-11-26-http-ab/`
(all three runs' JSON/PNG/serial, `SHA256SUMS`, and the shared image sha256).

Implication: the remaining blocker is the **universal e10s content-frame
handoff** — the content process produces a display list (and even a "first
paint" transaction) but the parent compositor never composites the non-root
content pipeline onto the visible surface (`about:blank` chrome-only frames do
composite).  It is not the sandbox (fails identically with the sandbox off),
not fonts, not the fixture, not `file://`, and not HTTP.

Earlier context, retested for this A/B: fonts are not the blocker either — the
committed **PASS** for the sandboxed multi-process `about:blank` window
(`evidence-2026-11-25-sandbox/window-map.log`) carries the same
`no fonts - init: 1 fonts: 7 loader: 0` annotation and the same
`libxul.so` `#PF` (`fileoff 0x6f1de45`, `cr2=0x0`), and the font-free fixture
also paints 0 px.  What the compositor *does* receive (from
`--ferrum-gfxlog`, Gecko's own `WebRenderBridgeParent` module): the root
chrome pipeline (`1300000000`, `root 1`, 17× `RecvSetDisplayList`) and one
non-root pipeline (`1500000000`, `root 0`) with `RecvSetDisplayList`.  So
display lists do cross; what is missing is the page's own frame on the
visible surface.

To reproduce the green render without it being a gate pass:

```sh
FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1 \
  python3 tests/firefox/iter_run.py --stage window-page
```

The fixture, QMP checks and documented 2026-11-25 measurements are unchanged
and are kept below as the single-process result.

`tests/firefox/window-page.html` is injected as `/window-page.html` by
`window_image.py`.  It is a 30vh `#ffffff` band with a 44px black heading
(`FERRUM LOCAL WINDOW PAGE M1`) above three equal `#d00000` / `#00a000` /
`#0000d0` blocks at 70vh, with no external resource.  The 2026-11-25 run's QMP
proof (single-process launch):

| Check | Required | Measured |
|---|---|---|
| visible Firefox toplevel | `WAYLAND-TOPLEVEL` + `TITLE` + `APPID` + `MAP`, app_id `firefox`, >=640x480 | title `Mozilla Firefox`, surface 42, rect 16,48 1128x861 |
| red block `#d00000` | >=1% of visible, tolerance 48 | 124,214 px, 14.64% |
| green block `#00a000` | >=1% of visible, tolerance 48 | 123,868 px, 14.60% |
| blue block `#0000d0` | >=1% of visible, tolerance 48 | 124,214 px, 14.64% |
| block order | red < green < blue centres, same vertical band | x=221 / 579.5 / 938, y=626.5; start y=454 |
| white band above blocks | >=70% near-white | y 289..432, 86.29% |
| visible text | >=200 dark pixels in the band | 20,431 px |
| headless / X11 / protocol / shm failure | none | none |
| Firefox + compositor alive at screenshot | required | both alive |

The harness polls up to 180 s after the toplevel maps: Firefox first maps
`about:blank`, then navigates and paints the local page (the blocks appeared
around 40 s after map in this run).  Early probe frames are white; the final
screenshot must contain all three block colours, the band and text, so an
early chrome-only or about:blank frame is never a PASS.  The JSON keeps the
last rejected pre-paint probe in `page_last_error` (this run: `only 0 red
pixels`) as evidence that those frames were rejected before convergence.  The
`about:blank` window gate above is unchanged and remains
`make test-firefox-window`.

The disposable window profile bypasses Firefox's first-run Terms-of-Use /
data-reporting window modal (`termsofuse.bypassNotification` and the
`datareporting.policy.*` bypasses used by Firefox's own remote test harness).
Its subdialog content does not paint on the M1 compositor; without the bypass
only `#window-modal-dialog::backdrop` (50% black) remains over the page.  If
that regresses, the page checker reports "half intensity" and names the
backdrop rather than silently accepting a dim window.

#### Diagnostics (off by default)

All three are opt-in and none is used by a gate:

| Variable | Effect |
|---|---|
| `FERRUM_FIREFOX_PAGE_GFXLOG=1` | `moz-launch --ferrum-gfxlog` sets Gecko `MOZ_LOG` (`WebRenderBridgeParent`, `fontlist`, `fontinit`, `textrun`, `nsDocShell`, `PresShell`, `nsRefreshDriver`, `DocumentChannel`, `DocLoader`, `ProcessIsolation`, `Process`, `ipc`, `BrowsingContext`, `CSMLog`, `nsStreamPump`, `nsPipe`, `nsThreadPool`, `HelperAppService`, `URILoader`) and `MOZ_LOG_FILE=/tmp/cache/gfx-%PID%.log`; the harness harvests the per-process files on PASS *and* FAIL.  `DocumentLoad`, `Navigation` and `BrowserChild` are not registered module names in this build and were replaced by the real ones above |
| `FERRUM_FIREFOX_PAGE_IPCDIAG=1` | `moz-launch --ferrum-ipcdiag` arms the kernel's bounded `FERRUM_LINUX_IPC_DIAG` tracing.  The serial log then carries `ipc-diag proc` (one line per live Linux thread group with Gecko's remote type and argv), `ipc-diag needles` (per-needle counts of `window-page`/`file://`/`PBrowser`/`PContent`/`DocumentChannel`/`OpenDocument`/`about:blank`/`moz-extension` in AF_UNIX payloads), `ipc-diag fx` (per-tgid sent/recv counts of fixture-bearing messages and their endpoint ids), `ipc-diag fxdump`/`fxhex` (one-shot full dump of the handoff message), and `ipc-diag chan[N]` (every message on the content channel after the fixture URI latches it, both directions, bounded).  The report JSON records the same lines under `ipc_diag` |
| `FERRUM_FIREFOX_PAGE_SINGLEPROCESS=1` / `_NOSANDBOX=1` / `_MINIMAL=1` / `_NOTEXT=1` | the A/B launches in the table above; never a gate pass |
| `FERRUM_FIREFOX_PAGE_URL=<url>` | replace the window-page URL (e.g. `http://10.0.2.2:8765/window-page.html`); the window stage attaches `-nic user,model=e1000` for non-`file://` URLs.  Same pixel checker; a test-input override, not a relaxation |
| `FERRUM_FIREFOX_PAGE_TAG=<name>` | keep a per-run copy `build/firefox-window-page-bios-<name>.{json,log,png}` so an A/B pair does not overwrite one JSON |
| `FERRUM_FIREFOX_WINDOW_EXTRA_PREFS=<file>` | append extra prefs to the disposable profile's `user.js` (used for `browser.tabs.remote.separateFileUriProcess=false`); the default shipped profile is unchanged |
| `FERRUM_FIREFOX_PAGE_LOGFULL=1` | store each per-process `MOZ_LOG` in full instead of the bounded head+tail+evidence slice (larger report JSON) |
| `FERRUM_FIREFOX_PAGE_DIMS=1` | loads `tests/firefox/window-page-dims.html`, the gate fixture plus a script that reports the **content process's own** `window.innerWidth/Height`, visual viewport and `document.body` box through `document.title` (the parent forwards titles to the compositor as `WAYLAND-TITLE`; a sandboxed content child's `dump()` does not reach the serial console).  The harness records them as `content_dimensions` in the report JSON and returns `result: DIAGNOSTIC` (it never runs the pixel gate); never a gate pass |

`MOZ_LOG_FILE` with a `%PID%` token is a *template*: NSPR leaves the token
unexpanded and appends its own suffix, so the files are named
`gfx--main.3%.log.moz_log` / `gfx--child.54%.log.child-2.moz_log`.  The
harvester therefore matches `gfx-*.moz_log` instead of an anchored
`gfx-main.<pid>.log`, and it terminates each `cat` with an explicit
`echo GFX-LOG-END-n` rather than the shell prompt, because the prompt appears
in the echoed command line and the compositor keeps printing
`WAYLAND-COMMIT` lines from another task.

A stored per-process log is clipped to a head, a tail **and** every
navigation-evidence line from the omitted middle (`GFX_LOG_EVIDENCE` in
`firefox_test.py`).  The middle matters: the parent's
`OpenDocument [uri=file:///disk/window-page.html]` sits at roughly byte
907,000 of a ~1.53 MB log, so a plain head+tail slice removed exactly the
lines a "did the navigation start?" question needs, and once produced a false
"the parent never sees the URL" conclusion.  The report also carries
per-process counters under `gfx_navigation` (`open_document`,
`trigger_redirect`, `redirect_finished`, `shutdown_statuses`,
`document_uris`, …) so that question is answered by the JSON instead of by
grepping a truncated blob.  `tests/firefox/log_evidence_test.py` is the
host-side regression test for both (`python3 tests/firefox/log_evidence_test.py`,
no guest needed).

The harvester also writes the **unclipped** body to
`build/<tag>-mozlog-<file>.txt` whenever a body is longer than the clip and
records the path under `gfx_log_files`.  Grep those files rather than the
clipped JSON when a question needs the middle of a log: an earlier analysis
read only the clipped blob and wrongly concluded that the parent never logged
the fixture URL (see `docs/COMPAT.md`).

Committed evidence: `tests/firefox/evidence-2026-11-25/window-page.{png,log,json}`.

#### What the IPC trace says about the current page blocker

The page stage is currently **FAIL** on the default multi-process launch (the
2026-11-25 PASS above predates the gate and used the single-process
environment).  The one current, reproducible fact worth recording here is what
the kernel trace proves about the abort window, because it removes a whole
class of hypotheses:

* The browser **does** construct a `file:// Content` content process and **does**
  hand it the URI.  `ipc-diag fx` counts parent `tgid=3` sent 3 / received 7
  and content `tgid=73` sent 7 / received 3 on one endpoint pair, and the
  596-byte handoff payload reads `...file:///disk/window-page.html...`.
* In the abort window (after the child's `OnRedirectVerifyCallback aRv=0` and
  before `ShutdownListeners status=80004005`) the child sends **zero**
  messages, has **no** failed syscall naming the document and never opens
  `/disk/window-page.html`.  It is not waiting for a parent reply.
* Of the nine `DocumentChannel` redirects in that run, the eight that succeed
  log `FinishReplacementChannelSetup aResult=0` followed by
  `ResumeSuspendedChannel`; the fixture's single redirect logs
  `aResult=80004005` and never reaches `ResumeSuspendedChannel`.

So the defect is the child's own replacement-channel setup, and a child-side
diagnostic (not another parent-side routing A/B) is what the next attempt
needs.  Full narrative and line numbers: `docs/COMPAT.md`, "The child's side
of the replacement channel".

| file | bytes | sha256 |
|---|---:|---|
| `window-page.png` (1280x800) | 49,206 | `8d7cf2b039001941619f989a6421164ee6695fc1529fe09620c255cb3805d466` |
| `window-page.log` | 29,112 | `083e6f51c6b6d9ed8d9877adc180e1274f75ad966c30aa451729392c5797171b` |
| `window-page.json` | 7,712 | `3af51a8e2306ad9c1135dd2679796063943e61124e83c7b7c3bd9eb16e0f53cd` |
| `build/firefox-window-bios.img` | 2,147,483,648 (sparse) | `7baada5447ce638df883944d2e0c8d6352414f56e937468148d78164325553b7` |

Exact command (BIOS-only, quiet host):

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
QEMU_SLOTS=1 TEST_TMPDIR=/tmp \
  FIREFOX_WINDOW_PAGE_EVIDENCE=tests/firefox/evidence-2026-11-25 \
  make test-firefox-window-page
```

This proves a local `file://` page renders inside the real Firefox Wayland
toplevel.  It does not prove network/HTTP(S) content, TLS or certificate
trust, guest NSS use, input/scroll/IME/clipboard, Zen/WebKit/Chrome parity,
GPU/EGL/GBM or physical-hardware behavior.

The `about:blank` gate was re-run after the page fixture and TOU bypass were
added to the same image: `make test-firefox-window` is **PASS** again with
QMP 1280x800, lower 60% near-white **95.38%**, chrome non-white **21.98%**,
outside non-white **100.0%**, and a byte-identical `window-map.png`
(`2ce58979...`).  The page support did not change the blank-window rule.

### Known limit: 512-byte argv/env strings (parent-owned kernel gap)

The window prefs initially used the plan's `MOZ_DEFAULT_PREFS` path.  The live
`execve` rejects an 875-byte environment string with `ENAMETOOLONG`:

```text
MOZ-LAUNCH-EXEC-FAIL /disk/firefox/firefox-bin: errno=36 File name too long
```

Cause (fixed 2026-11-24 by `0d8b3b6d`): `kernel/src/linux.rs::read_str_array()`
used `LINUX_PATH_MAX` (512 bytes) for **every** argv/env string. Linux allows
a single argument or environment string up to 128 KiB. The kernel now uses
`LINUX_ARG_STRING_MAX = 128 KiB` per string and a 1 MiB total argv+envp budget
across 64 entries, with fallible allocation and `E2BIG` on overflow; path
buffers remain at `LINUX_PATH_MAX`.

Proof: a static self-exec probe that passes an 8 KiB `FERRUM_BIG` environment
value exits **42** only when the full value survives, on the laptop's FerrumOS
image. `make test-exec` (BIOS+UEFI) and `make test-linux` pass on the merged
kernel. The probe is checked in as `tests/linux/argexec_probe.c` and runs in
`make test-linux`.

The window M1 harness still deliberately supplies prefs through the disposable
profile's `user.js` and unsets `MOZ_DEFAULT_PREFS`; that is the documented
profile-isolation route, not a cap workaround. A direct Firefox
`MOZ_DEFAULT_PREFS` run is not claimed here.

Remaining bounds: a pointer array longer than 64 is still silently truncated
at 64, and the 1 MiB total budget is below Linux's 2 MiB `ARG_MAX`. Those are
deliberate bounded limits, not the old 512-byte per-string bug.

### Network window gate (`window-net`, 2026-11-28)

`make test-firefox-window-net` runs the same real Firefox/Wayland toplevel
twice on a CA-bearing disposable image:

1. **Redirect + trusted HTTPS.** The launch URL is
   `http://10.0.2.2:<http-port>/redirect`; the host fixture server answers
   `302 Location: https://10.0.2.2:<https-port>/window-net.html`.  The HTTPS
   listener uses a server certificate signed by a generated test CA whose
   `subjectAltName` is `IP:10.0.2.2,DNS:firefox.test`.  The CA is imported
   into the profile copy's real NSS store with `certutil -A -t "C,,"`; TLS
   verification is never disabled.  PASS requires the QMP page pixels and the
   exact `xdg_toplevel` title `FERRUM-NET https://10.0.2.2:<https-port>/window-net.html`,
   which the fixture sets from `location.href` only after the content process
   loads and executes it.  The host log must contain the HTTP `302` and a
   trusted HTTPS `GET ... 200`.
2. **Untrusted TLS.** The launch URL points at a second HTTPS listener with a
   self-signed certificate that is not in NSS.  PASS requires a failed TLS
   handshake in the host log, **no HTTP request** on that listener (no
   plaintext fallback), no `FERRUM-NET` title, and no fixture colour blocks in
   the QMP frame.  The rendered frame is Firefox's certificate-error page; the
   gate does not OCR its text.

Commands:

```sh
make test-firefox-window-net
# focused, with KVM on a host that has /dev/kvm:
FERRUM_FIREFOX_ACCEL=kvm make test-firefox-window-net
```

The CA and server keys are generated under `build/firefox-net-certs/` (never
committed); the image stamp includes the CA hash, so a changed CA rebuilds the
image.  The combined report is `build/firefox-window-net-bios.json`, with the
per-stage serial/JSON/PNG files under `build/` and the fixture server's JSONL
log at `build/firefox-net-server.jsonl`.

Non-claims: this proves Firefox's NSS trust path and certificate rejection
for the two test certificates, not the public Web PKI, EV/CT, OCSP/CRL,
HTTP/2/HTTP/3, redirects beyond one 302, proxy/PAC, HSTS, or a general
network-stack audit.  The error page is proven by the failed handshake and
the absence of the fixture, not by reading its text.

### External HTTPS on the QEMU test bench (manual probe, 2026-12-18)

The window image's profile left Firefox's AAAA/DoH/HTTP3 paths enabled.
QEMU user-net has no globally routable IPv6, so an external load failed with
Firefox's "Problem loading page" even though the guest's IPv4 DNS, UDP, TCP
and TLS paths worked (the native browser loads `https://example.com/` on the
same image; see `make test-browser-external`).

The guest DNS server is the slirp IPv4 resolver (`10.0.2.3`).  The test
profile now sets:

```js
user_pref("network.dns.disableIPv6", true);
user_pref("network.trr.mode", 5);
user_pref("network.http.http3.enable", false);
```

With those prefs, a manual BIOS/q35/TCG boot of the browser-full window image
(`firefox-window-net-bios.img`, e1000 user-net) rendered
`https://example.com/` as a real page (tab title `Example Domain`, content
pixels, multilingual text), and loaded `https://www.youtube.com/`.

The earlier "blank after four minutes" observation was premature.  Under TCG
the YouTube app shell first paints a loading skeleton and later replaces it:
with the RAM profile copied to `/tmp/profile` (avoiding multi-second FFS2
profile commits), `FERRUM_FIREFOX_TCG_TB=1024`, and the reduced-motion /
30 Hz test-profile prefs, the homepage fully rendered (logo, search bar,
sign-in button, feed message) and the watch page rendered the player
container, video title, channel and recommendation thumbnails.  YouTube's
player then refused this host's IP with **"Sign in to confirm you're not a
bot"** on both the watch page and a normal page-referred embed.  That is a
YouTube server-side anti-abuse response, not a FerrumOS failure; YouTube
playback is therefore **not** claimed.  No committed gate has been rerun with
the network prefs yet.

**Media decoder fix (2026-12-19).** The pinned FFmpeg DSOs were previously
built audio-only, so Firefox's H.264/AAC MP4 path failed with
`no decoder found for video/avc` / `audio/mp4a-latm`.
`compat/firefox/build-libavcodec.sh` now also enables the `h264`, `aac`,
`vp8`, `vp9` and `av1` decoders and the `h264`, `aac`, `av1` parsers.
`window_image.py` stages those DSOs under `/lib` for every window/desktop
image (not only `with_audio`) and includes their hashes in the image
signature.  A 4 s local H.264/AAC MP4 served over HTTP played in the real
Firefox window on a fresh integration2-built image: the page's muted autoplay
`playing` event set the toplevel title to `MEDIA-LOCAL-OK`, QMP frames showed
the test pattern pixels, and the serial log had no decode errors.  This is a
manual probe; a dedicated media gate is still future work.

The same network prefs are emitted by `compat/firefox/stage-profile.py` and
appended to the window profile by `tests/firefox/window-prefs.js`.

### Guest NSS client-certificate gate (`window-nss`, PASS 2026-11-30)

`make test-firefox-window-nss` builds a disposable image whose profile has a
generated PKCS#12 client identity imported into the real `cert9.db`/`key4.db`
(`pk12util`, then `certutil -M -t u,u,u`), with the test CA imported afterwards
so it keeps `C,,` trust.  The host fixture server starts its HTTPS listener
with `ssl.CERT_REQUIRED` and logs the peer certificate subject.

**PASS (BIOS/q35/TCG, sandbox level 3):** the guest completed the mutual-TLS
handshake and fetched `window-net.html`:

```
{"event":"request","scheme":"https","path":"/window-net.html","status":200,
 "client_cert_cn":"FerrumOS NSS Client",
 "client_cert_serial":"46E134318F5BE3C5C50EEC00E353D785E35307BA"}
```

QMP 1280x800: visible toplevel `16,48 1128x861`, title `Mozilla Firefox`,
red/green/blue blocks 189,588 / 189,036 / 110,556 px, white band 88.14% with
17,466 dark text px; content process `Seccomp: 2`, `NoNewPrivs: 1`, 45
sandboxed tasks.  The page-controlled title proof is
`FERRUM-NET https://10.0.2.2:33195/window-net.html`.  Committed evidence:
`tests/firefox/evidence-2026-11-30-audio-nss/nss-window-pass.{json,log,png}`
and `firefox-net-server.jsonl`.

The run uses a bounded profile strategy.  The seeded profile is on the writable
FFS2 image, but direct FFS2 profile writes produced **35–58 s** COW commits and
timed out before the toplevel map.  The image now also carries a
`/firefox-profile-ram` variant that differs from the real store only in
`pkcs11.txt`'s `configdir='/tmp/profile'`; the harness copies it to `/tmp`
(**8.49 s**) and launches `--profile /tmp/profile`.  The guest then opens the
real cert9/key4 DBs from RAM with zero `ffs2: slow commit` lines.  This is a
RAM copy of an FFS2-seeded store, not FFS2 persistence of browser writes.

The host half remains independently proven: `certutil -L` lists
`Ferrum Client u,u,u`, `certutil -K` lists its RSA key, and the CA is `C,,`.

### Audio gates (`window-audio` blocked at AudioIPC; `window-audio-headless` PASS 2026-11-30)

`make test-firefox-window-audio` adds `window-audio.html` (the same
red/green/blue/white/text layout as `window-page.html`) plus a deterministic
784 Hz, 48 kHz, six-second mono WAV.  It stages the native
`/disk/bin/pulseaudio` and the host libpulse closure, starts the native server
with a 256-byte cookie, launches the normal sandboxed e10s window with
`PULSE_SERVER=unix:/tmp/pulse/native` and `PULSE_COOKIE=/disk/etc/pulse-cookie`,
and waits for the media element's title to reach `FERRUM-AUDIO DONE`.

**Sandboxed status: BLOCKED at AudioIPC.**  With the staged FFmpeg DSO the
media element now reaches `LOADING, METADATA, DATA, CANPLAY, PLAYING`, but the
native server receives **no** `PULSE-CLIENT-ACCEPT`, no `AudioIPC Client`
thread is created, and the element never reaches `DONE`.  Firefox logs
`media.cubeb.sandbox: true`; setting the pref false while the content sandbox
is enabled is overridden (`media.cubeb.sandbox: false, but content sandbox
enabled - forcing true`).  A kernel `sendmsg` to the AudioIPC endpoint returns
EPIPE.  This is a real AudioIPC/socket-handshake blocker, not a Pulse protocol
failure.

A merged-kernel check (2026-11-30, `ffx-next` `2a3cfc8d` = main `49925655`'s
AF_UNIX/epoll fixes + futex fix `6cae1a9e`) with the full FFS2-seeded RAM
profile got further: the content process (`Child 95`) and media utility
(`Child 120`) start, the state server receives `LOADING, METADATA, DATA,
CANPLAY, PLAYING` (`slow_requests=1`, `state_requests=6`), and Firefox saves
the screenshot.  It still logs `media.cubeb.sandbox: true` and
`media.audioipc.stack_size: 262144`, produces no `PULSE-CLIENT-ACCEPT`/
`PULSE-STREAM-NEW`, and QEMU's WAV is a 44-byte header.  The AudioIPC
content->parent handshake is still the blocker; no sandboxed-audio or
QMP-pixel claim is added.  Evidence:
`tests/firefox/evidence-2026-11-30-merged-audio-blocked/`.

The headless stage also honors `FERRUM_FIREFOX_RAM_PROFILE=1`: it copies the
image's full `/firefox-profile-ram/default` to `/tmp/profile` (7.68 s in the
merged check) so profile writes are not FFS2 COW commits.  This is a bounded
test strategy, not persistence of browser writes.

**Headless audio gate: PASS** (`make test-firefox-audio-headless`).  It runs
the same image, native Pulse server, real libpulse/cubeb, HDA codec and QEMU
`-audiodev wav` capture, but launches Firefox `--headless` with
`moz-launch --ferrum-no-content-sandbox` and a profile pref
`media.cubeb.sandbox=false`, so cubeb opens libpulse in-process.  The fixture
reports states over HTTP and holds the screenshot load event open with a
parser-blocking `/slow.js` that is released by the terminal state.  Measured
PASS:

```
LOADING -> METADATA -> DATA -> CANPLAY -> PLAYING (x5) -> DONE
PULSE-CLIENT-ACCEPT / PULSE-AUTH-OK version=20
PULSE-STREAM-NEW rate=48000 ch=1 fmt=5
QEMU WAV 48 kHz stereo: RMS 4073, peak 12000, 784 Hz bin 250.88x neighbours,
active 20.10 s
```

Firefox's clean exit after the screenshot was **not observed** on this TCG
host; that shutdown hang is recorded as a separate blocker, not hidden.  The
audio stage makes **no content-sandbox, QMP-pixel or toplevel claim**; the
sandboxed window gate above remains the stricter target.  The WAV stream ran
~23 s for the 6 s fixture while keeping the 784 Hz pitch; that TCG timing
stretch is recorded and is not real-time parity.  The native server's proplist
value framing was fixed separately and probe-verified with real `pactl`
(`pactl list short clients/sinks` exit 0).

Committed evidence: `tests/firefox/evidence-2026-11-30-audio-nss/`.

The `window` stage proves only that the real Firefox binary creates a Wayland
connection, binds the required globals, maps a blank `about:blank`
xdg_toplevel, commits software `wl_shm` buffers, and that the compositor scans
it out.  The `window-page` stage additionally proves that the same process
renders the local `file:///disk/window-page.html` fixture inside that toplevel
with the expected block colours, white band and text pixels.  The `window-net`
stage proves the same fixture over a real host HTTP/HTTPS pair, including one
redirect, a test-CA-trusted HTTPS load and an untrusted-certificate rejection.
None of these stages proves input/scroll, IME, clipboard, DnD, accessibility,
GPU/EGL/GBM/dmabuf, resize, X11/XWayland, UEFI, a GNOME/KDE/Hyprland desktop,
the public Web PKI or physical-hardware behavior.  The audio stage is a local
PCM file through the native Pulse server and HDA only: no Web Audio, network
media, PipeWire, capture, HDMI/DP/USB audio or physical-hardware claim.  All
guest evidence is QEMU TCG/KVM on the test host.

## Stages and PASS rules

| stage | command | PASS rule |
|-------|---------|-----------|
| boot | shell prompt | prompt appears |
| version | `firefox-bin --version` | `Mozilla Firefox 160.0.1` and `linux: pid N exited (0)`; PASS on BIOS+UEFI |
| wrapper | `firefox --version` | informational; known ET_EXEC-at-0x200000 blocker is `BLOCKED`, not PASS |
| nss | host Firefox opens a profile copy, guest boots with seeded DB, DB extracted | host Firefox exit 0 + `cert9.db` written + 120 roots readable; guest DB still queryable with same root count. Guest NSS mutual-TLS is the PASS row below. |
| headless blank | `--screenshot /disk/ff-blank.png about:blank` | real PNG decodes, dimensions >= 320x240 and an expected white about:blank page |
| headless page | `--screenshot /disk/ff-page.png file:///disk/firefox-test.html` | real PNG decodes and contains non-background red/green/blue paint |
| window | non-headless Firefox on the shipped Wayland compositor, `about:blank` | full `WAYLAND-*` marker set, `xdg_toplevel` titled Mozilla Firefox/app_id firefox, QMP toplevel pixels (near-white content + non-white chrome), no headless/X11/shm/crash marker; see the M1 section above |
| window-page | the same non-headless path at `file:///disk/window-page.html` | everything the `window` stage requires at the protocol level, plus QMP proof of large red/green/blue page blocks, a white band and dark text pixels inside the visible toplevel; no headless/X11/shm/crash marker |
| window-net | non-headless Firefox on the shipped Wayland compositor at `http://10.0.2.2:<port>/redirect` (302 to trusted HTTPS) and at an untrusted HTTPS URL | redirect: QMP page pixels plus the exact `FERRUM-NET https://...` toplevel title, host log 302 + HTTPS 200; TLS failure: failed handshake, no HTTP request on the rejected listener, no fixture title/pixels; see the network section |
| window-nss | non-headless Firefox at a trusted HTTPS URL whose listener requires a client certificate | **PASS 2026-11-30**: guest mutual TLS with `CN=FerrumOS NSS Client`, QMP page pixels, `Seccomp: 2`/`NoNewPrivs: 1`; RAM profile copied from FFS2 (8.49 s, zero lazy FFS2 commits); see the NSS section |
| window-audio | non-headless Firefox at `file:///disk/window-audio.html`, native PulseAudio server + host libpulse/cubeb + HDA/WAV capture | **BLOCKED at AudioIPC** on this host: media states reach `PLAYING`, but no Pulse client/stream and no AudioIPC client thread; see the audio section |
| window-audio-headless | headless Firefox at `file:///disk/window-audio-headless.html`, native PulseAudio server + in-process cubeb/libpulse + HDA/WAV capture | **PASS 2026-11-30**: states through `DONE`, `PULSE-STREAM-NEW`, QEMU WAV 784 Hz/RMS 4073; no content-sandbox, QMP-pixel or toplevel claim; Firefox clean exit not observed; see the audio section |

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
build/firefox-window-bios.img                    window milestone image (2 GiB sparse)
build/firefox-window-bios.log/.json/.png/.ppm    window serial, report, QMP frame
build/firefox-window-page-bios.log/.json/.png/.ppm  window-page serial, report, QMP frame
build/firefox-window-audio-bios.json             audio-gate report (blocked at AudioIPC)
build/firefox-audio-headless-bios.json/.log      headless audio PASS report/serial
build/firefox-audio-headless-bios.img            audio image (2 GiB sparse)
build/firefox-audio-qemu.wav                     QEMU HDA capture (44 bytes until a stream starts)
build/firefox-window-nss-bios.json               NSS mutual-TLS PASS report
build/firefox-window-nss-bios.png                NSS QMP frame
build/firefox-net-server.jsonl                   client-cert fixture request log
tests/firefox/evidence-2026-11-24/window-map.*   committed blank-window evidence
tests/firefox/evidence-2026-11-25/window-page.*  historical single-process evidence
tests/firefox/evidence-2026-11-28-mmapfix/*      committed e10s window/page evidence
tests/firefox/evidence-2026-11-30-audio-nss/*    committed audio + guest NSS PASS evidence
```

The harness reports the staged NSS policy (`nss-policy.json`: 120 roots, `C,,`,
SHA-256s), the host-Firefox open/write proof, and the extracted guest
`cert9.db`/`key4.db`/`pkcs11.txt` with a `certutil -L` root count.  It never
fakes a certificate store and never turns a blocked guest start into a
page-render PASS.  See `docs/COMPAT.md`.
