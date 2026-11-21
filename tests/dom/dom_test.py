#!/usr/bin/env python3
"""M3/M4 evidence: Boa creates and mutates a DOM, dumps it to FerrumFS, and
the in-tree browser renders that page; serial PASS lines plus a PNG.

The browser still uses its own ES5 interpreter for live page scripts.  This
test proves the *Boa-created DOM* survives serialisation and is laid out and
painted by the browser, while tests/nativejs proves the engine itself.
"""
from __future__ import annotations

import os
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
from native_qemu import Qemu  # noqa: E402
import prepare_image  # noqa: E402


def read_ppm(path):
    deadline = time.monotonic() + 30
    data = b""
    while time.monotonic() < deadline:
        try:
            data = open(path, "rb").read()
        except FileNotFoundError:
            data = b""
        if data.startswith(b"P6") and len(data) > 1024 * 768:
            break
        time.sleep(0.2)
    if not data.startswith(b"P6"):
        raise RuntimeError(f"{path}: not a P6 PPM ({len(data)} bytes)")
    assert data.startswith(b"P6"), path
    pos = 2
    vals = []
    while len(vals) < 3:
        while data[pos:pos + 1].isspace():
            pos += 1
        if data[pos:pos + 1] == b"#":
            while data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while not data[pos:pos + 1].isspace():
            pos += 1
        vals.append(int(data[start:pos]))
    pos += 1
    w, h, mx = vals
    return w, h, data[pos:]


def stats(px):
    dark = bright = colorful = 0
    n = len(px) // 3
    for i in range(0, n, 7):
        r, g, b = px[3 * i], px[3 * i + 1], px[3 * i + 2]
        if r + g + b < 180:
            dark += 1
        if r + g + b > 420:
            bright += 1
        if max(r, g, b) - min(r, g, b) > 40:
            colorful += 1
    return {"dark": dark, "bright": bright, "colorful": colorful}


def main() -> int:
    image = os.path.join(BUILD, "nativejs.img")
    base = os.path.join(BUILD, "ferrum-bios.img")
    if not os.path.exists(base):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 1
    prepare_image.prepare(
        base,
        image,
        [(os.path.join(ROOT, "tests", "dom", "dom_test.js"), "/dom_test.js")],
    )
    mon = os.path.join(BUILD, "dom-monitor.sock")
    for p in (mon,):
        try:
            os.unlink(p)
        except FileNotFoundError:
            pass
    q = Qemu(image, timeout=900.0, vga=True, monitor=mon)
    ok = True
    try:
        if not q.wait_for(b"FerrumOS shell", timeout=240):
            raise RuntimeError("no shell prompt")
        q.wait_prompt(30)

        out = q.run(
            "run /disk/bin/js /disk/dom_test.js --dump-dom /disk/dom_out.html",
            timeout=600,
        )
        text = out.decode("utf-8", "replace")
        print(text)
        for needle in ("DOM PASS", "PASS dom_events", "PASS dom_load"):
            if needle not in text:
                print(f"FAIL: missing {needle}")
                ok = False
        if "dom_out.html" not in q.run("dls /", timeout=60).decode("utf-8", "replace"):
            print("FAIL: dom_out.html not written")
            ok = False

        q.send("run /bin/browser file:///disk/dom_out.html")
        if not q.wait_for(b"[browser] ", timeout=300):
            print("FAIL: browser did not start")
            ok = False
        else:
            # Read the browser log line.
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                if b"\n" in q.buf[q.buf.find(b"[browser] "):]:
                    break
                q._pump(deadline)
            idx = q.buf.find(b"[browser] ")
            line = bytes(q.buf[idx:q.buf.find(b"\n", idx)])
            print(line.decode("latin-1", "replace"))
            if b"status=file" not in line and b"status=disk" not in line:
                print("FAIL: browser did not load file:///disk/dom_out.html")
                ok = False

        ppm = os.path.join(BUILD, "dom-browser.ppm")
        try:
            os.unlink(ppm)
        except FileNotFoundError:
            pass
        q.screendump(ppm)
        w, h, px = read_ppm(ppm)
        st = stats(px)
        print(f"screenshot {ppm} {w}x{h} {st}")
        if st["bright"] < 100:
            print("FAIL: screenshot has too little rendered text")
            ok = False
        try:
            from PIL import Image
            Image.open(ppm).save(os.path.join(BUILD, "dom-browser.png"))
            print(os.path.join(BUILD, "dom-browser.png"))
        except Exception as e:
            print(f"PNG conversion skipped: {e}")

        # Leave the browser.
        q.proc.stdin.write(b"\x11")
        q.proc.stdin.flush()
        q.wait_for(b"ferrum:", timeout=60)
        return 0 if ok else 2
    finally:
        q.close()


if __name__ == "__main__":
    raise SystemExit(main())
