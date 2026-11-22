#!/usr/bin/env python3
"""Host-only end-to-end runner for user/browser/http2.rs.

Compiles the production HTTP/2 module with a plain TCP transport and drives
it against the same Python fixture used by the QEMU test.  This proves frame
and HPACK behaviour without spending TCG time; ALPN/rustls are covered by
tests/browser/http2/http2_test.py.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, HERE)

from h2_server import H2Server  # noqa: E402

TITLE = re.compile(r"<title>([^<]*)</title>")


def main() -> int:
    os.makedirs(BUILD, exist_ok=True)
    exe = os.path.join(BUILD, "h2-host-client")
    r = subprocess.run(
        ["rustc", "--edition", "2021", "-O", "-o", exe,
         os.path.join(HERE, "host_client.rs")],
        cwd=ROOT, capture_output=True, text=True)
    if r.returncode != 0:
        print(r.stderr[-4000:], file=sys.stderr)
        print("RESULT: FAIL (host client build)")
        return 1

    log = []
    srv = H2Server(None, None, None, log, "hostplain", plain=True)
    failures = []

    def run(path):
        p = subprocess.run(
            [exe, "127.0.0.1", str(srv.port), path],
            capture_output=True, text=True, timeout=60)
        if p.returncode != 0:
            print(p.stderr[-1000:], file=sys.stderr)
            return None, ""
        lines = p.stdout.splitlines()
        fields = dict(re.findall(r"(\w+)=([^ ]*)", lines[0])) if lines else {}
        body = lines[1][len("bodytext="):] if len(lines) > 1 else ""
        return fields, body

    def check(cond, msg):
        if cond:
            print(f"  PASS  {msg}")
        else:
            print(f"  FAIL  {msg}")
            failures.append(msg)

    try:
        f, body = run("/")
        check(f and f.get("status") == "200" and f.get("err") == "0",
              "host: 200 response decoded")
        check("H2-OK" in body, "host: body rendered (H2-OK)")

        f, body = run("/large-header")
        check(f and f.get("status") == "200", "host: 20 KiB HEADERS+CONTINUATION")
        check("H2-LARGE-HEADER" in body, "host: large header block page")

        f, body = run("/large-body")
        check(f and f.get("status") == "200", "host: large DATA body status")
        check(f and int(f.get("body", "0")) > 300000,
              "host: large DATA body length >300000")
        check("H2-LARGE-BODY" in body, "host: large DATA body title")

        f, _body = run("/huff-redirect")
        check(f and f.get("status") == "302", "host: Huffman 302 status decoded")
        check(f and f.get("loc") == "/huffman-final",
              "host: Huffman location value decoded")
        f, body = run("/huffman-final")
        check(f and f.get("status") == "200", "host: Huffman target status")
        check("H2-HUFF" in body, "host: Huffman target page")

        f, _body = run("/redirect")
        check(f and f.get("status") == "302" and f.get("loc") == "/final",
              "host: plain redirect fields decoded")

        f, _body = run("/empty")
        check(f and f.get("status") == "204", "host: 204 END_STREAM response")
        check(f and f.get("body") == "0", "host: 204 has no body")

        for path, label in [
            ("/bad-frame", "HEADERS on stream 0"),
            ("/bad-hpack", "HPACK index 0"),
            ("/bad-continuation", "CONTINUATION interleave"),
            ("/oversize-headers", "oversized header list"),
            ("/rst", "RST_STREAM"),
            ("/goaway", "GOAWAY"),
        ]:
            f, _body = run(path)
            check(f is not None and f.get("err") not in (None, "0"),
                  f"host: {label} rejected (err={f.get('err') if f else 'crash'})")
    finally:
        try:
            srv.sock.close()
        except OSError:
            pass

    if failures:
        print(f"RESULT: FAIL ({len(failures)} host HTTP/2 checks)")
        return 1
    print("RESULT: PASS (host HTTP/2 framing/HPACK integration)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
