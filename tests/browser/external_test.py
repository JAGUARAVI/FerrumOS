#!/usr/bin/env python3
"""FerrumOS browser external-site test (BIOS, QEMU/TCG, slirp).

Boots a copy of the BIOS image with QEMU user-mode networking (e1000, no
guestfwd fixtures) and loads a real public page through the whole stack the
shipping browser uses:

    DNS (slirp -> 10.0.2.3) -> TCP -> TLS 1.3 (webpki roots, SNI)
    -> ALPN h2 -> HTTP/2 GET -> HTML parse -> layout -> paint

The page under test is https://example.com/, chosen because it is small,
stable, has no JavaScript or images, and states its own title ("Example
Domain").  A QMP screendump then proves the *pixels*, not just the serial log:

  * the viewport is painted with the page background (#0d1117), not the
    kernel text console (which is pure black with 6-16 log colours);
  * the content area carries a text-shaped set of bright pixels.

The serial line must also report secure=1, status=200, a TLS version, an
ALPN protocol and the expected title.

Network policy: if this host cannot resolve/connect to example.com:443 the
test prints SKIP with the exact failing layer and exits 0.  It never reports
a pass without a rendered page.

Usage:
    tests/browser/external_test.py
    tests/browser/external_test.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import datetime
import os
import re
import shutil
import socket
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import browser_test as bt  # noqa: E402

ROOT = bt.ROOT
BUILD = bt.BUILD

HOST = "example.com"
URL = b"https://example.com/"
TITLE = b"Example Domain"
PAGE_BG = (13, 17, 23)  # the browser's page background (0x0d1117)


def note(msg: str):
    print(msg, flush=True)


def preflight(host: str, port: int = 443, timeout: float = 8.0):
    """Check this host's own outbound DNS + TCP before blaming the guest.

    Returns (ok, detail).  A failure here is an environment limitation, not a
    browser result, so the caller skips instead of failing.
    """
    try:
        infos = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    except OSError as exc:
        return False, f"DNS lookup for {host} failed: {exc}"
    last = None
    for fam, typ, proto, _, addr in infos:
        s = socket.socket(fam, typ, proto)
        s.settimeout(timeout)
        try:
            s.connect(addr)
            return True, f"TCP connect to {addr[0]}:{port} ok"
        except OSError as exc:
            last = exc
        finally:
            try:
                s.close()
            except OSError:
                pass
    return False, f"TCP connect to {host}:{port} failed: {last}"


def region_stats(px, w, h, box):
    """Dominant colour and non-background/bright pixel counts for a region."""
    x0, y0, x1, y1 = box
    x0 = max(0, x0); y0 = max(0, y0)
    x1 = min(w, x1); y1 = min(h, y1)
    counts = {}
    total = 0
    for y in range(y0, y1):
        base = y * w
        for x in range(x0, x1):
            o = (base + x) * 3
            c = (px[o], px[o + 1], px[o + 2])
            counts[c] = counts.get(c, 0) + 1
            total += 1
    dom, dom_n = max(counts.items(), key=lambda kv: kv[1])
    bright = sum(n for (r, g, b), n in counts.items() if r + g + b > 400)
    return {
        "colors": len(counts),
        "dom": dom,
        "nonbg": total - dom_n,
        "frac": (total - dom_n) / total if total else 0.0,
        "bright": bright,
        "total": total,
    }


def near(a, b, tol=6):
    return all(abs(x - y) <= tol for x, y in zip(a, b))


def run(args) -> int:
    failures = []
    shots = []
    notes = []

    def check(ok, label):
        notes.append(("PASS" if ok else "FAIL", label))
        note(f"  {'PASS' if ok else 'FAIL'}  {label}")
        if not ok:
            failures.append(label)

    ok, detail = preflight(HOST)
    note(f"host network preflight: {detail}")
    if not ok:
        note(f"SKIP: this host cannot reach {HOST}:443 ({detail});")
        note("      the external-site gate needs outbound DNS + TCP from the host")
        note("      because QEMU slirp forwards guest connections through it.")
        return 0

    class A:
        pass

    a = A()
    a.image = args.image
    a.qemu = args.qemu
    a.timeout = args.timeout
    a.kvm = (not args.no_kvm) and os.path.exists("/dev/kvm")
    a.net = True
    a.http_port = 0
    a.no_net = False

    if not os.path.exists(a.image):
        note(f"FAILED: image not found: {a.image}")
        return 1

    sess = bt.Session(a, guestfwd=[])
    load_line = b""
    try:
        sess.start()
        sess.serial.read_until(b"ferrum:/#", timeout=a.timeout)
        note(f"booted {a.image} (kvm={a.kvm})")

        sess.serial.type_text(b"run /bin/browser " + URL + b"\n", delay=0.02)
        t0 = time.time()
        load_line = sess.read_line_after(b"[browser] ", timeout=a.timeout)
        note(f"load line after {time.time() - t0:.1f}s: "
             + load_line.decode("latin-1", "replace").strip())
        # read_line_after returns everything up to the marker too, which can
        # include an earlier '[browserimg] summary ... cache_bytes=0' line.
        # Parse only the actual '[browser] url=...' record.
        idx = load_line.rfind(b"[browser] url=")
        rec = load_line[idx:] if idx >= 0 else load_line
        geom = sess.serial.read_until(b"[browsergeom] ", timeout=60)
        note("layout: " + geom.decode("latin-1", "replace").strip().splitlines()[-1][:120])

        # The browser re-presents its backbuffer after console diagnostics, so
        # a couple of seconds is enough for the first composed frame to be on
        # the front buffer even under TCG.
        png, w, h, px = sess.screenshot("browser-external-example", settle=2.0)
        shots.append(png)

        # --- serial claims -------------------------------------------------
        check(b"url=https://example.com/" in rec, "loaded https://example.com/")
        check(b"secure=1" in rec, "page reported as a secure (verified TLS) load")
        check(re.search(rb"status=200\b", rec) is not None, "HTTP status 200")
        m = re.search(rb"tlsver=(\d+)", rec)
        check(m is not None and int(m.group(1)) >= 12, "TLS 1.2+ negotiated")
        check(b"proto=h2" in rec or b"proto=http/1.1" in rec,
              "ALPN HTTP protocol negotiated")
        check(b"title=" + TITLE in rec, "parsed title 'Example Domain'")
        m = re.search(rb" bytes=(\d+)", rec)
        check(m is not None and int(m.group(1)) > 100, "non-trivial body bytes")
        check(b" status=error" not in rec, "no load error")

        # --- pixels --------------------------------------------------------
        viewport = (0, 72, w, h - 26)
        body = (60, 100, 540, 195)
        vs = region_stats(px, w, h, viewport)
        bs = region_stats(px, w, h, body)
        note(f"  viewport pixels={vs['total']} colors={vs['colors']} "
             f"dominant={vs['dom']} nonbg={vs['nonbg']} ({vs['frac']*100:.2f}%) "
             f"bright={vs['bright']}")
        note(f"  body text  colors={bs['colors']} nonbg={bs['nonbg']} "
             f"({bs['frac']*100:.2f}%) bright={bs['bright']}")
        check(near(vs["dom"], PAGE_BG), "viewport painted with the page background")
        check(vs["dom"] != (0, 0, 0), "viewport is not the black kernel text console")
        check(vs["frac"] >= 0.002, "page content covers the viewport (not blank)")
        check(vs["frac"] <= 0.40, "page content is sparse text, not a solid fill")
        check(bs["bright"] >= 500, "body text pixels visible")
        check(bs["frac"] >= 0.02, "body region carries text")

        # Evidence PNG, one per run.
        date = datetime.date.today().isoformat()
        ev = os.path.join(ROOT, "tests", "browser", f"evidence-{date}")
        os.makedirs(ev, exist_ok=True)
        dst = os.path.join(ev, "browser-external-example-com.png")
        shutil.copyfile(png, dst)
        note(f"  evidence {dst}")

        # --- clean exit ----------------------------------------------------
        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=60)
        last = tail.decode("latin-1", "replace").strip().splitlines()[-1]
        note("serial after Ctrl+Q: " + last)
        check(b"exited (0)" in tail, "Ctrl+Q exited the browser with status 0")
    except bt.Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(f"{type(exc).__name__}: {exc}")
    finally:
        try:
            if sess.serial:
                sess.serial.drain(0.3)
        except Exception:
            pass
        sess.stop()
        logtext = "".join(f"{k}  {v}\n" for k, v in notes)
        if sess.serial:
            logtext += "\n--- serial transcript ---\n"
            logtext += bytes(sess.serial.transcript).decode("latin-1", "replace")
        with open(os.path.join(BUILD, "browser-external-test.log"), "w") as f:
            f.write(logtext)
        note(f"log: {os.path.join(BUILD, 'browser-external-test.log')}")
        if not args.keep:
            shutil.rmtree(sess.dir, ignore_errors=True)
        else:
            note(f"kept temp dir: {sess.dir}")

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
    ap.add_argument("--timeout", type=float, default=300.0)
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir")
    return run(ap.parse_args())


if __name__ == "__main__":
    sys.exit(main())
