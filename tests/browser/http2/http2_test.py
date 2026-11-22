#!/usr/bin/env python3
"""FerrumOS browser HTTP/2 end-to-end test (BIOS, QEMU/TCG).

All TLS origins are static Linux-ABI fixtures started *inside* FerrumOS on
guest loopback, exactly like tests/browser/tls_test.py.  This avoids QEMU
user-net host-loopback timing flakiness and lets one origin serve many
sequential HTTP/2 connections.  The browser binary, rustls transport,
HPACK/framing code and trust store are the FerrumOS code under test; the
fixture only speaks enough TLS/HTTP/2 to exercise them.

Servers (guest 127.0.0.1):
  8443  valid cert, ALPN h2,      normal + malformed paths
  8444  valid cert, ALPN http/1.1 HTTP/1.1 fallback
  8445  valid cert, no ALPN       HTTP/1.1 fallback
  8446  valid cert, ALPN h2,      sends raw HTTP/1.1 (must not downgrade)
  8447  wrong-hostname cert, h2   must fail TLS
  8448  untrusted-CA cert, h2     must fail TLS

Usage:
    tests/browser/http2/http2_test.py
    tests/browser/http2/http2_test.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import datetime
import ipaddress
import os
import re
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
BROWSER_TESTS = os.path.dirname(HERE)  # tests/browser
ROOT = os.path.dirname(os.path.dirname(BROWSER_TESTS))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, HERE)
sys.path.insert(0, BROWSER_TESTS)

import browser_test as bt  # noqa: E402
import img_test as it  # noqa: E402
import tls_test as tt  # noqa: E402



def build_server() -> str:
    """Build the static Linux-ABI HTTP/2 fixture (cached in build/)."""
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    env["CARGO_TARGET_DIR"] = os.path.join(BUILD, "h2server-target")
    env["RUSTFLAGS"] = (
        "-C target-feature=+crt-static "
        "-C relocation-model=static "
        "-C link-arg=-no-pie "
        "-C link-arg=-fuse-ld=bfd "
        "-C link-arg=-Wl,-Ttext-segment=0x400000 "
        "-C strip=symbols"
    )
    server_dir = os.path.join(HERE, "server")
    r = subprocess.run(
        ["cargo", "build", "--release", "--offline"],
        cwd=server_dir, env=env, capture_output=True, text=True)
    if r.returncode != 0:
        raise bt.Fail(f"ferrum-h2server build failed:\n{r.stderr[-3000:]}")
    exe = os.path.join(BUILD, "h2server-target", "release", "ferrum-h2server")
    if not os.path.exists(exe):
        raise bt.Fail("ferrum-h2server build produced no binary")
    return exe


def build_certs(work):
    from cryptography import x509

    def ip(addr):
        return x509.IPAddress(ipaddress.IPv4Address(addr))

    ca, ca_key = tt.make_ca(
        os.path.join(work, "ca.pem"), os.path.join(work, "ca.key"),
        "Ferrum HTTP/2 Test CA")
    other, other_key = tt.make_ca(
        os.path.join(work, "other.pem"), os.path.join(work, "other.key"),
        "Ferrum HTTP/2 Untrusted CA")
    ca_der = os.path.join(work, "ca.der")
    from cryptography.hazmat.primitives import serialization
    with open(ca_der, "wb") as f:
        f.write(ca.public_bytes(serialization.Encoding.DER))

    def leaf(name, issuer, issuer_key, san):
        cp = os.path.join(work, name + ".pem")
        kp = os.path.join(work, name + ".key")
        cert, key = tt.make_cert(cp, kp, issuer, issuer_key, san)
        cd = os.path.join(work, name + ".cert.der")
        kd = os.path.join(work, name + ".key.der")
        tt.write_der(cert, key, cd, kd)
        return cd, kd

    valid = leaf("valid", ca, ca_key, [ip("127.0.0.1"), x509.DNSName("localhost")])
    wrong = leaf("wrong", ca, ca_key, [x509.DNSName("wrong.example")])
    untrusted = leaf("untrusted", other, other_key, [ip("127.0.0.1")])
    return ca_der, valid, wrong, untrusted


def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    failures = []
    shots = []
    log = []
    work = tempfile.mkdtemp(prefix="ferrum-http2-")
    sess = None

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    try:
        ca_der, valid, wrong, untrusted = build_certs(work)
        server = build_server()
        note(f"h2 fixture: {server} ({os.path.getsize(server)} bytes)")

        specs = [
            ("h2", 8443, ["--cert", "/disk/h2/valid.cert", "--key",
                           "/disk/h2/valid.key", "--alpn", "h2", "--mode", "h2"]),
            ("h1", 8444, ["--cert", "/disk/h2/valid.cert", "--key",
                           "/disk/h2/valid.key", "--alpn", "http1", "--mode", "h1"]),
            ("noalpn", 8445, ["--cert", "/disk/h2/valid.cert", "--key",
                               "/disk/h2/valid.key", "--alpn", "none", "--mode", "h1"]),
            ("h2http1", 8446, ["--cert", "/disk/h2/valid.cert", "--key",
                                "/disk/h2/valid.key", "--alpn", "h2", "--mode", "h2http1"]),
            ("wrong", 8447, ["--cert", "/disk/h2/wrong.cert", "--key",
                              "/disk/h2/wrong.key", "--alpn", "h2", "--mode", "h2"]),
            ("untrusted", 8448, ["--cert", "/disk/h2/untrusted.cert", "--key",
                                  "/disk/h2/untrusted.key", "--alpn", "h2", "--mode", "h2"]),
        ]

        files = [
            (server, "/bin/h2server"),
            (ca_der, "/h2/ca.der"),
            (valid[0], "/h2/valid.cert"), (valid[1], "/h2/valid.key"),
            (wrong[0], "/h2/wrong.cert"), (wrong[1], "/h2/wrong.key"),
            (untrusted[0], "/h2/untrusted.cert"),
            (untrusted[1], "/h2/untrusted.key"),
        ]
        disk = it.inject_files(os.path.abspath(args.image), files, work)
        note(f"test image {disk}")

        a = type("A", (), {})()
        a.qemu = args.qemu
        a.image = disk
        a.timeout = args.timeout
        a.net = True
        a.kvm = os.path.exists("/dev/kvm") and not args.no_kvm
        a.keep = args.keep
        a.http_port = 0
        sess = bt.Session(a, guestfwd=[])
        note(f"booting {args.image} (BIOS, TCG, in-guest HTTP/2 fixture)")
        sess.start()

        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        if b"KERNEL PANIC" in boot:
            raise bt.Fail("kernel panic during boot")
        note("boot prompt seen")

        for name, port, extra in specs:
            cmd = f"linux-spawn /disk/bin/h2server --port {port} " + " ".join(extra)
            sess.serial.type_text(cmd.encode() + b"\n", delay=0.012)
            mark = f"H2-SERVER-READY port={port}".encode()
            try:
                sess.serial.read_until(mark, timeout=args.timeout)
            except bt.Fail as exc:
                raise bt.Fail(f"h2 fixture {name} did not start: {exc}")
        note(f"started {len(specs)} in-guest HTTP/2/TLS fixtures")

        base = "https://127.0.0.1:8443"
        sess.serial.type_text(
            b"run /bin/browser --ca /disk/h2/ca.der " + base.encode() + b"/\n",
            delay=0.02)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=200" in load, "HTTP/2 page returns 200")
        check(b"secure=1" in load, "HTTP/2 page is marked secure")
        check(b"tlsver=13" in load, "TLS 1.3 negotiated")
        check(b"proto=h2" in load, "ALPN selected h2 and the browser used it")
        check(b"title=H2-OK" in load, "HTTP/2 body decoded and title parsed")
        png, w, hgt, px = sess.screenshot("browser-http2-ok", settle=2.0)
        shots.append(png)
        st = bt.stats(px, w, hgt)
        note(f"  screenshot {png} colors={st['colors']} green={st['green']} bright={st['bright']}")
        check(st["green"] > 300, "green HTTP/2 fixture accent bar painted")
        check(st["bright"] > 250, "HTTP/2 page body text visible")

        def navigate(url, timeout=None):
            sess.serial.type_text(b"\x0c", delay=0.15)
            import time
            time.sleep(0.25)
            sess.serial.type_text(url.encode() + b"\n", delay=0.28)
            got = sess.read_line_after(b"[browser] ", timeout=timeout or args.timeout)
            note("browser log: " + got.decode("latin-1", "replace").strip())
            return got

        load = navigate(base + "/huff-redirect")
        check(b"status=200" in load, "Huffman-encoded 302 redirect followed")
        check(b"title=H2-HUFF" in load, "Huffman literal location decoded")
        check(b"final=" + base.encode() + b"/huffman-final" in load,
              "final URL is the Huffman redirect target")

        load = navigate(base + "/redirect")
        check(b"status=200" in load, "HTTP/2 302 redirect returns 200")
        check(b"title=H2-FINAL" in load, "HTTP/2 redirect target rendered")
        check(b"final=" + base.encode() + b"/final" in load,
              "final URL is the HTTP/2 redirect target")

        transcript = bytes(sess.serial.transcript)
        h2_reqs = transcript.count(b"H2-REQUEST ")
        note(f"  in-guest fixture logged {h2_reqs} HTTP/2 requests")
        check(h2_reqs >= 5, "server saw multiple sequential HTTP/2 requests")
        for path in (b"/", b"/huff-redirect", b"/huffman-final",
                     b"/redirect", b"/final"):
            check(b"H2-REQUEST " + path + b"\r\n" in transcript,
                  "fixture saw request " + path.decode())

        def expect_protocol_error(path, label):
            got = navigate(path)
            check(b"status=error" in got or b"status=HTTP/2 error" in got,
                  f"{label}: reported as an error")
            check(b"HTTP/2 protocol error" in got,
                  f"{label}: clear protocol-error page")
            return got

        expect_protocol_error(base + "/bad-frame", "HEADERS on stream 0")
        expect_protocol_error(base + "/bad-hpack", "HPACK index 0")
        expect_protocol_error(base + "/bad-continuation",
                              "frame interleaved with CONTINUATION")
        expect_protocol_error(base + "/rst", "RST_STREAM")
        expect_protocol_error(base + "/goaway", "GOAWAY before END_STREAM")

        got = navigate("https://127.0.0.1:8446/")
        check(b"status=200" not in got,
              "raw HTTP/1.1 after h2 ALPN is not accepted as a page")
        check(b"HTTP/2 protocol error" in got,
              "post-TLS protocol mismatch is reported, not downgraded")

        got = navigate("https://127.0.0.1:8444/")
        check(b"status=200" in got, "HTTP/1.1 fallback page returns 200")
        check(b"proto=http/1.1" in got,
              "ALPN http/1.1 fallback selected the HTTP/1.1 transport")
        check(b"title=H1-FALLBACK" in got, "HTTP/1.1 fallback page rendered")

        got = navigate("https://127.0.0.1:8445/")
        check(b"status=200" in got, "no-ALPN server returns 200 over HTTP/1.1")
        check(b"proto=http/1.1" in got,
              "absent ALPN falls back to HTTP/1.1")
        check(b"title=H1-NOALPN" in got, "no-ALPN HTTP/1.1 page rendered")

        got = navigate("https://127.0.0.1:8447/")
        check(b"status=tls" in got, "wrong-hostname certificate rejected on h2 server")
        check(b"title=TLS connection failed" in got,
              "wrong-hostname failure shows the TLS error page")
        transcript = bytes(sess.serial.transcript)
        check(b"NotValidForName" in transcript or b"not valid for name" in transcript.lower(),
              "wrong-hostname reason names the host-name check")

        got = navigate("https://127.0.0.1:8448/")
        check(b"status=tls" in got, "untrusted CA rejected on h2 server")
        check(b"title=TLS connection failed" in got,
              "untrusted CA failure shows the TLS error page")
        transcript = bytes(sess.serial.transcript)
        check(b"UnknownIssuer" in transcript, "untrusted CA reason is UnknownIssuer")

        got = navigate(base + "/")
        check(b"status=200" in got and b"proto=h2" in got,
              "valid HTTP/2 still works after every failure")
        check(b"title=H2-OK" in got, "post-failure HTTP/2 page rendered")
        png, w, hgt, px = sess.screenshot("browser-http2-recovery", settle=1.2)
        shots.append(png)

        transcript = bytes(sess.serial.transcript)
        check(b"H1-REQUEST /" in transcript, "fixture saw an HTTP/1.1 request")
        check(b"H2-SERVER-READY port=8443 mode=h2 alpn=h2" in transcript,
              "h2 fixture started with ALPN h2")
        check(b"H2-SERVER-READY port=8444 mode=h1 alpn=http1" in transcript,
              "HTTP/1.1 fallback fixture started with ALPN http/1.1")
        check(b"H2-SERVER-READY port=8445 mode=h1 alpn=none" in transcript,
              "no-ALPN fallback fixture started with no ALPN")

        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=30)
        note("serial after Ctrl+Q: " +
             tail.decode("latin-1", "replace").strip().splitlines()[-1])
        check(b"run: pid" in tail and b"exited (0)" in tail,
              "Ctrl+Q exited the HTTP/2 browser with status 0")

    except bt.Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        import traceback
        traceback.print_exc()
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        if sess is not None:
            try:
                if sess.serial:
                    sess.serial.drain(0.3)
            except Exception:
                pass
            sess.stop()
        logtext = "\n".join(log) + "\n"
        if sess is not None and sess.serial:
            logtext += "\n--- serial transcript ---\n"
            logtext += bytes(sess.serial.transcript).decode("latin-1", "replace")
        try:
            with open(os.path.join(BUILD, "browser-http2-test.log"), "w") as f:
                f.write(logtext)
            note(f"log: {os.path.join(BUILD, 'browser-http2-test.log')}")
        except Exception:
            pass
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            note(f"kept temp dir: {work}")

    note("")
    note("screenshots:")
    for s in shots:
        note(f"  {s}")
    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        return 1
    note("RESULT: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=240.0)
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep certs and disk copy")
    return run(ap.parse_args())


if __name__ == "__main__":
    sys.exit(main())
