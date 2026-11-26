# Firefox window-page A/B: `file://` vs `http://` vs `separateFileUriProcess=false` (2026-11-26)

All three runs use the same kernel, the same 2 GiB window image (sha256
`8059d30a3d1dd581e880c0cfbb1a5210d2e54388784888d0e90bacd4ea169e56`), the
same default disposable profile (content sandbox level 3, e10s on) and the
same pixel checker.  The page bytes are the repository fixture
`tests/firefox/window-page.html` (sha256
`5e90ce46d86ad71d30b7ab6aa1fa06e7e4f98ffb2db43e711235f625bba14f5b`); the
`http://` run also has the host's access log line
`GET /window-page.html HTTP/1.1 200` during the guest run.

| File | Launch | Content process | Result | red / green / blue |
|---|---|---|---|---|
| `window-page-file-default.*` | `file:///disk/window-page.html` | `file:// Content`, `Seccomp: 2`, `NoNewPrivs: 1` | FAIL | 0 / 0 / 0 px |
| `window-page-http-default.*` | `http://10.0.2.2:8765/window-page.html` | `Web Content`, `Seccomp: 2`, `NoNewPrivs: 1` | FAIL | 0 / 0 / 0 px |
| `window-page-file-sepfileuri-off.*` | same `file://` URL, profile adds `browser.tabs.remote.separateFileUriProcess=false` | `Web Content`, `Seccomp: 2`, `NoNewPrivs: 1` | FAIL | 0 / 0 / 0 px |

`http://` also fails and forcing the document into the normal `web` content
process also fails, so the failure is not Firefox's separate `file://` remote
type, its broker file-read policy or the `file://` network layer.  No run
weakens the sandbox: every log carries `MOZ-LAUNCH-SANDBOX content=enabled
e10s=enabled ... MOZ_DISABLE_CONTENT_SANDBOX=unset MOZ_FORCE_DISABLE_E10S=unset`,
no run has `SandboxBroker: denied` for the fixture, and every content leader
reports `Seccomp: 2` / `NoNewPrivs: 1`.

All three frames: the compositor paints its chrome (near-white content 90.78%
/ 91.6% / 90.78%, 67,433 / 64,583 / 67,433 dark pixels) and no page block at
all.  All three JSONs carry the measured `page_pixels_fail` numbers.

All three GFX logs show the same handoff point: the content process runs
`PresShell::Paint, first paint` and `Completed transaction id 1`, the parent
`WebRenderBridgeParent` receives `RecvSetDisplayList` for the non-root content
pipeline `PipelineId 1500000000 root 0`, and never calls `CompositeToTarget` /
`MaybeGenerateFrame` for it.

Reproduce (the HTTP run needs a host server bound so slirp can reach it):

```sh
cd tests/firefox && python3 -m http.server 8765 --bind 0.0.0.0 &
FERRUM_FIREFOX_PAGE_TAG=file-default \
  python3 tests/firefox/firefox_test.py --mode bios --stage window-page --timeout 1800
FERRUM_FIREFOX_PAGE_URL=http://10.0.2.2:8765/window-page.html \
FERRUM_FIREFOX_PAGE_TAG=http-default \
  python3 tests/firefox/firefox_test.py --mode bios --stage window-page --timeout 1800
FERRUM_FIREFOX_PAGE_TAG=file-sepfileuri-off \
FERRUM_FIREFOX_WINDOW_EXTRA_PREFS=tests/firefox/window-prefs-separate-file-uri-off.js \
  python3 tests/firefox/firefox_test.py --mode bios --stage window-page --timeout 1800
```

The third image was built with `FERRUM_FIREFOX_WINDOW_EXTRA_PREFS` set, which
is recorded in that run's `image_sha256`; the default profile and shipped
image are unchanged.

## Hashes of the environment used

- kernel `build/kernel.bin` sha256
  `d3bd3f20f95cf7130c42456988f505b86e6cf4327c2c4d52b4868df239cf7ffb`
- window image sha256 `0f3a1f2b266aa2eb33577c74873a9583cecdbf771c83797af62e4de27da54948`
  for the `separateFileUriProcess=false` run (built with
  `FERRUM_FIREFOX_WINDOW_EXTRA_PREFS`), and
  `8059d30a3d1dd581e880c0cfbb1a5210d2e54388784888d0e90bacd4ea169e56` for the
  default `file://` and `http://` runs; the JSON `image_sha256` in each file
  is authoritative.
- base commit `06d522fc` on branch `ffx-http`.
