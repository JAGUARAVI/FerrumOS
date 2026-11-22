#!/usr/bin/env python3
"""Host full-stack HTTP/2 over TLS test for the FerrumOS browser client.

Links the exact production `user/browser/http2.rs` with the exact production
`third_party/tls` ferrum-tls transport, using host sockets in place of the
kernel syscalls.  The origin is `tests/browser/http2/h2_server.py` over TLS
with ALPN h2.  This proves large HEADERS/DATA, Huffman, redirects and
malformed-frame rejection without QEMU's TCG/loopback limits.  The QEMU test
then proves the same client inside FerrumOS with rustls, ALPN fallback, the
browser UI and certificate failures.

Built/run by `make test-browser-http2`.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(HERE)))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.dirname(HERE))

import tls_test as tt  # noqa: E402
from h2_server import H2Server  # noqa: E402

TITLE = re.compile(r"<title>([^<]*)</title>")


def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    failures = []

    def check(cond, msg):
        if cond:
            print(f"  PASS  {msg}")
        else:
            print(f"  FAIL  {msg}")
            failures.append(msg)

    exe = os.path.join(BUILD, "h2-host-tls-client")
    r = subprocess.run(
        ["rustc", "--edition", "2021", "-O", "-C", "panic=abort",
         "-L", f"dependency={os.path.join(BUILD, 'tls', 'deps')}",
         "--extern", f"ferrum_tls={os.path.join(BUILD, 'tls', 'libferrum_tls.rlib')}",
         "-o", exe, os.path.join(HERE, "host_tls_client.rs")],
        cwd=ROOT, capture_output=True, text=True)
    if r.returncode != 0:
        print(r.stderr[-4000:], file=sys.stderr)
        print("RESULT: FAIL (host TLS client build)")
        return 1

    work = tempfile.mkdtemp(prefix="ferrum-h2tls-")
    try:
        from cryptography import x509
        import ipaddress
        from cryptography.hazmat.primitives import serialization

        def ip(a):
            return x509.IPAddress(ipaddress.IPv4Address(a))

        ca, ca_key = tt.make_ca(
            os.path.join(work, "ca.pem"), os.path.join(work, "ca.key"),
            "Ferrum HTTP/2 Host TLS CA")
        cp = os.path.join(work, "s.pem")
        kp = os.path.join(work, "s.key")
        tt.make_cert(cp, kp, ca, ca_key,
                     [ip("127.0.0.1"), x509.DNSName("localhost")])
        ca_der = os.path.join(work, "ca.der")
        with open(ca_der, "wb") as f:
            f.write(ca.public_bytes(serialization.Encoding.DER))

        slog = []
        srv = H2Server(cp, kp, ["h2"], slog, "hosttls")

        def run_case(path, expect_body=0):
            p = subprocess.run(
                [exe, ca_der, "localhost", str(srv.port), path,
                 str(expect_body)],
                capture_output=True, text=True, timeout=120)
            if p.returncode != 0:
                print(p.stdout, p.stderr, file=sys.stderr)
                return None, ""
            lines = p.stdout.splitlines()
            tls = dict(re.findall(r"(\w+)=([^ ]*)", lines[0])) if lines else {}
            info = dict(re.findall(r"(\w+)=([^ ]*)", lines[1])) if len(lines) > 1 else {}
            body = lines[2][len("bodytext="):] if len(lines) > 2 else ""
            return (info, tls), body

        res, body = run_case("/")
        check(res and res[0].get("err") == "0" and res[0].get("status") == "200",
              "host TLS: 200 over rustls + h2")
        check(res and res[1].get("alpn") == "h2", "host TLS: ALPN h2 negotiated")
        check(res and res[1].get("tlsver") == "13", "host TLS: TLS 1.3")
        check("H2-OK" in body, "host TLS: page body decoded")

        res, body = run_case("/large-header")
        check(res and res[0].get("status") == "200",
              "host TLS: 20 KiB response header block")
        check("H2-LARGE-HEADER" in body,
              "host TLS: HEADERS + CONTINUATION decoded")

        res, body = run_case("/large-body", 300000)
        check(res and res[0].get("status") == "200", "host TLS: large DATA status")
        n = int(res[0].get("body", "0")) if res else 0
        check(n > 300000, f"host TLS: large DATA body complete ({n} bytes)")
        check("H2-LARGE-BODY" in body, "host TLS: large body title")

        res, _ = run_case("/huff-redirect")
        check(res and res[0].get("status") == "302", "host TLS: Huffman 302")
        check(res and res[0].get("loc") == "/huffman-final",
              "host TLS: Huffman location value")
        res, body = run_case("/huffman-final")
        check("H2-HUFF" in body, "host TLS: Huffman target page")

        res, _ = run_case("/redirect")
        check(res and res[0].get("status") == "302"
              and res[0].get("loc") == "/final", "host TLS: plain redirect fields")

        res, _ = run_case("/empty")
        check(res and res[0].get("status") == "204", "host TLS: 204 END_STREAM")

        for path, label in [
            ("/bad-frame", "HEADERS on stream 0"),
            ("/bad-hpack", "HPACK index 0"),
            ("/bad-continuation", "CONTINUATION interleave"),
            ("/oversize-headers", "oversized header list"),
            ("/rst", "RST_STREAM"),
            ("/goaway", "GOAWAY"),
        ]:
            res, _ = run_case(path)
            check(res is not None and res[0].get("err") not in (None, "0"),
                  f"host TLS: {label} rejected")
        try:
            srv.sock.close()
        except OSError:
            pass
    finally:
        import shutil
        shutil.rmtree(work, ignore_errors=True)

    if failures:
        print(f"RESULT: FAIL ({len(failures)} host TLS HTTP/2 checks)")
        return 1
    print("RESULT: PASS (host TLS HTTP/2 full-stack)")
    return 0


if __name__ == "__main__":
    import argparse
    ap = argparse.ArgumentParser()
    ap.add_argument("--unused", default="")
    sys.exit(run(ap.parse_args()))
