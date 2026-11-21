#!/usr/bin/env python3
"""Run M0/M1/M2 native-JS acceptance on FerrumOS (BIOS, i440fx, TCG).

  * M0: real ES2024 features via /disk/bin/js /disk/m0.js
  * M1: quoted `-e` and a file with classes/private fields/generators/promises
  * M2: timers, fetch over SYS_SOCKET, localStorage/sessionStorage

The image is a copy of build/ferrum-bios.img with the test scripts injected
into the FerrumFS partition.  An HTTP fixture is served on 127.0.0.1:8010;
QEMU user-net makes it reachable as 10.0.2.2:8010.
"""
from __future__ import annotations

import http.server
import os
import socket
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
SITE = os.path.join(ROOT, "tests", "nativejs", "site")
PORT = 8010
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
from native_qemu import Qemu  # noqa: E402
import prepare_image  # noqa: E402


class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=SITE, **kw)

    def log_message(self, *a):
        pass


def serve() -> http.server.ThreadingHTTPServer:
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


def main() -> int:
    base = os.path.join(BUILD, "ferrum-bios.img")
    image = os.path.join(BUILD, "nativejs.img")
    if not os.path.exists(base):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 1
    prepare_image.prepare(
        base,
        image,
        [
            (os.path.join(ROOT, "tests", "nativejs", n), "/" + n)
            for n in ("m0.js", "m1.js", "m2.js")
        ],
    )
    srv = serve()
    q = Qemu(image, timeout=900.0)
    ok = True
    try:
        if not q.wait_for(b"FerrumOS shell", timeout=300):
            raise RuntimeError("no shell prompt")
        q.wait_prompt(30)

        cases = [
            ("run /disk/bin/js /disk/m0.js", ["M0 PASS"]),
            ("run /disk/bin/js -e 'let x = 40; x + 2'", ["42"]),
            (
                "run /disk/bin/js /disk/m1.js",
                ["M1 PASS", "PASS promise_async 7", "PASS class_private"],
            ),
            (
                "run /disk/bin/js /disk/m2.js",
                [
                    "M2 PASS",
                    "PASS fetch native-fetch-ok",
                    "PASS timer true",
                    "PASS storage v42",
                    "PASS microtask",
                    "PASS date",
                ],
            ),
        ]
        for cmd, needles in cases:
            out = q.run(cmd, timeout=600).decode("utf-8", "replace")
            print(out)
            for n in needles:
                if n not in out:
                    print(f"FAIL: {cmd}: missing {n!r}")
                    ok = False
        return 0 if ok else 2
    finally:
        q.close()
        srv.shutdown()


if __name__ == "__main__":
    raise SystemExit(main())
