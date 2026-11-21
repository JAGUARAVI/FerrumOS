# Boa DOM → browser render test

`dom_test.js` runs under `/disk/bin/js` (native Boa, `int 0x80`) and:

* creates `div`/`h1`/`button`/`input`/`ul`/`li`/`canvas`,
* sets `textContent`, `id`, `className`, attributes and `innerHTML`,
* registers click/input/keydown listeners and dispatches events,
* calls `querySelectorAll`, `classList`, `Canvas.getContext("2d")`,
* sets `document.title`.

It prints `DOM PASS` and `--dump-dom /disk/dom_out.html` writes the mutated
body as a tiny HTML file.  The test then boots QEMU with a VGA device, runs
the existing in-tree browser on `file:///disk/dom_out.html`, checks the
`[browser]` serial line (`title=DOM Test`) and saves a 1024x768 PNG.

```sh
export PATH=$HOME/.cargo/bin:/usr/sbin:$PATH
make test-dom
# build/dom-browser.ppm, build/dom-browser.png
```

This is a **file-based bridge**, not live Boa-in-browser scripting.  The
browser's own ES5 interpreter is still what executes page `<script>` tags;
the value proven here is that the Boa DOM serializer produces valid HTML that
the browser lays out and paints.

The browser test must use i440fx (`-M pc`) because `/disk` is the ATA/FerrumFS
mount; the stock `make test-browser` harness stays on q35 and still passes
unchanged.
