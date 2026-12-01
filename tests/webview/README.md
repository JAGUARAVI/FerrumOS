# Native webview gate

`make test-webview` runs `webview_test.py` on BIOS + q35 + virtio-gpu with
QMP input and screendumps.  It injects the current compositor and
`/bin/webview` into a disposable FFS2 image, serves the local HTTP fixture
through slirp `guestfwd`, and drives one chrome-less xdg_toplevel through:

* `file://` HTML/CSS/JS (`site/index.html`, `site/next.html`) and HTTP
  (`http/`), with QMP colour/pixel checks;
* pointer focus, keyboard typing, wheel and PageDown scrolling, F11
  configure/ack resize and Escape close;
* Ctrl+A/C/V through the native kernel text clipboard, then `/bin/clipread`
  after the view exits;
* `ferrum.postMessage()` -> host and host -> `ferrumOnNative()`;
* link navigation, Backspace history and a missing-file error page.

The view is the in-tree browser engine behind a host adapter
(`user/webview/`), not a second engine.  It is not WebKit/Chromium/Electron
parity; see the webview section in `docs/BROWSER.md`.  Frames from the
recorded run are committed under `evidence-2026-12-01/` when present.
