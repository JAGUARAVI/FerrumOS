# Firefox window gates after page-cache reverse-map reclaim (2026-11-28)

This directory records the two non-headless Firefox gates and the focused
page-cache pressure reproducer on the `mmapfix` branch.

## Image

Built by `tests/firefox/window_image.ensure_image(..., rebuild=True,
with_desktop=True, with_firefox_compositor=True)` on the KVM host:

| Item | Value |
|---|---|
| image | `build/firefox-window-bios.img`, 2,147,483,648 bytes (441 MiB allocated) |
| image sha256 | `0aae4ec0fd68a2cdd12dbdea408f916eb90a0e2bc7e9552c28e7e9e8414b6a66` |
| kernel sha256 | `3b05e34f1ef1e0c89a9a90435ccad6284b610abb11c1f1a543fbc72f4d0c8a36` |
| kernel size | 12,725,832 bytes |
| `/bin/sandbox-status` sha256 | `627e7757002ba7ddea0463f7865dfde237a53c0d275cc8cf8023722bb24684bc` |

The builder's `with_firefox_compositor=True` is required because both gate
commands launch `/disk/bin/wayland-shipped`; the combined image also carries
`/bin/wayland-native` and `/bin/ferrum-desktop`.  The gate was run with
`--skip-image-build` so the harness used this exact image instead of
re-building its default (non-desktop) window image.

## Commands (BIOS, QEMU KVM, q35 + virtio-gpu + virtio-tablet)

```
python3 -c "import sys; sys.path.insert(0,'tests/firefox'); import window_image; print(window_image.ensure_image(out='build/firefox-window-bios.img', rebuild=True, with_desktop=True, with_firefox_compositor=True))"
FERRUM_FIREFOX_ACCEL=kvm PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
  python3 tests/firefox/firefox_test.py --mode bios --stage window \
  --timeout 1000 --window-image build/firefox-window-bios.img --skip-image-build
FERRUM_FIREFOX_ACCEL=kvm PATH=$PWD/tools/qemu-slots:$PATH QEMU_SLOTS=1 \
  python3 tests/firefox/firefox_test.py --mode bios --stage window-page \
  --timeout 1000 --window-image build/firefox-window-bios.img --skip-image-build
```

## Results

`window` (`window-harness.log`, `window.log`, `window.json`, `window.png`):

```
PASS xdg_toplevel: title="Mozilla Firefox" app_id="firefox" surface=41 rect=(16, 48, 1332, 804)
PASS content sandbox: level 3 (seccomp-bpf + broker), 1 content process with Seccomp: 2, NoNewPrivs: 1 (44 sandboxed tasks)
      pid 91 name='Web Content' NSpid=91
PASS pixels: QMP 1280x800, lower 60% near-white 97.94% (>80%), top chrome non-white 19.52%, outside non-white 100.0%
RESULT: PASS
```

`window-page` (`window-page-harness.log`, `window-page.log`,
`window-page.json`, `window-page.png`):

```
PASS xdg_toplevel: title="Mozilla Firefox" app_id="firefox" surface=35 rect=(16, 48, 1332, 804)
PASS content sandbox: level 3 (seccomp-bpf + broker), 1 content process with Seccomp: 2, NoNewPrivs: 1 (58 sandboxed tasks)
      pid 72 name='file:// Content' NSpid=72
PASS page: file:///disk/window-page.html inside the mapped toplevel
PASS pixels: QMP 1280x800, visible 1264x752, red 189588 px (19.95%), green 189036 px (19.89%), blue 170940 px (17.98%)
PASS band: y 191..334 near-white 89.85% (>=70%), dark text 16668 px (>=200); blocks start y=356
RESULT: PASS
```

The window PNG sha256 is
`2da6f0c4bfcf07361ebe62fe57c627ec7d250af879ef08a400b939786f52edc2`; the
page PNG sha256 is
`96fd6a59ed6482e6bed9d75239d78d73d95a0009582b4167ba80f8c58c1ece9b`.

## Focused page-cache pressure reproducer

`tests/linux/pagecache_pressure.c` maps a file larger than the runtime cache,
touches every page, and then faults a fresh `MAP_SHARED` page.  With a 512 MiB
guest the cache is 16,367 pages (64 MiB); the file is capacity + 16 MiB.

Fixed kernel (`pagecache-pressure-final.log`):

```
PC-PRESSURE-CAPACITY capacity=16367 len=83816448
PC-PRESSURE-TOUCHED touched=20463
PC-PRESSURE-SHARED value=T
PC-PRESSURE-OK capacity=16367 touched=20463 evictions=4346 mapped_refs=16114 resident=16367
```

Pre-fix kernel from the 07:15 image (`kernel-prefix.bin`, 12,726,272 bytes;
`pagecache-pressure-prefix.log`): the private mapped-file scan completes, then
the fresh `MAP_SHARED` fault dies before `PC-PRESSURE-SHARED`/`PC-PRESSURE-OK`:

```
PC-PRESSURE-CAPACITY capacity=16367 len=83816448
PC-PRESSURE-TOUCHED touched=20463
linux: pid 3 exited (0)
```

That is the same `fault_in_page` failure that produced the Firefox content
SIGSEGV; the fixed kernel reclaims 4,346 clean mapped pages and the shared
fault succeeds.

## Notes and non-claims

* One earlier run of the final image (before the last sandbox-status reprint
  fix) failed with a glibc `allocatestack.c:380` assertion after a
  `Failed to launch tab subprocess` warning; a rerun with the same image
  passed.  A clean-only image also flaked once at the sandbox scan and then
  passed both gates.  The recorded runs are real passes; the content-process
  launch race is **not** claimed fixed.
* `sandbox-status` now waits up to 300 s for a live content-process leader
  (the harness reads for 330 s) and reprints a pid whose name changes to a
  content name.  The proof still requires `tgid == pid`, a
  `Web Content`/`file:// Content`/`Isolated Web Co` name, `Seccomp: 2` and
  `NoNewPrivs: 1`.
* Only clean mapped file pages are reclaimed.  Dirty mapped pages stay pinned
  for their msync/writeback path; a cache kept entirely dirty can still
  exhaust.  No swap, no writeback daemon, no general page reclaim.
* QEMU KVM on the 16-core host is the test machine; no physical-hardware
  Firefox, network/TLS, input/IME, GPU/EGL or Zen/WebKit/Chrome claim.
