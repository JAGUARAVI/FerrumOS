#!/usr/bin/env python3
"""Native Ferrum browser engine test (DOM/HTML/CSS/JS, no Blitz/Linux ABI).

Boots a copy of the BIOS image, injects tests/browser/native/engine.html into
the FFS2 partition with hostfs, opens it over file:// in the Boa-linked
`/bin/browser`, and checks:

  * serial PASS/FAIL markers from the page's inline JavaScript
  * the computed cascade/specificity/inheritance/important results
  * DOM creation, insertion, removal, clone, innerHTML and selectors
  * malformed HTML recovery, raw script text, table/li implicit closes
  * form values, programmatic input/key/click/submit events
  * closures, prototypes/new/this, exceptions, arrays/strings/JSON
  * 0 ms and delayed timers, then a real QMP tablet click that is
    preventDefault()ed by a native listener (no navigation)
  * framebuffer pixels for the flex row and painted CSS boxes

Usage:
    python3 tests/browser/native_test.py
    python3 tests/browser/native_test.py --keep
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HERE = os.path.join(ROOT, "tests", "browser")
PAGE = os.path.join(HERE, "native", "engine.html")
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
import browser_test as bt  # noqa: E402
import js_test as jt  # noqa: E402
import memops_test as mo  # noqa: E402

# The engine page's counted NATIVE PASS checks.  Raised with every new
# assertion block (CSS white-space/text-transform/letter-spacing/opacity/
# box-sizing add 11: nine computed-style checks and two DOM-text checks).
EXPECTED_PASS = 80
COLOR_RED = (0xE0, 0x40, 0x40)
COLOR_GREEN = (0x40, 0xD0, 0x60)
COLOR_BLUE = (0x40, 0x60, 0xE0)
COLOR_PAINT = (0x1E, 0x90, 0xFF)


class Fail(Exception):
    pass


def inject(disk_path: str, work: str, files):
    fs_base = os.path.join(BUILD, "ffs2.img")
    if not os.path.exists(fs_base):
        raise Fail(f"missing {fs_base}; run make")
    hostfs = jt.build_hostfs()
    fs = os.path.join(work, "ferrumfs-native.img")
    shutil.copyfile(fs_base, fs)
    for host, guest in files:
        subprocess_run([hostfs, "--image", fs, "--put", host, guest])
    disk = bytearray(open(disk_path, "rb").read())
    lba, sectors = jt.find_fs_partition(disk)
    payload = open(fs, "rb").read()
    if len(payload) > sectors * 512:
        raise Fail("FFS2 payload does not fit the partition")
    off = lba * 512
    disk[off:off + len(payload)] = payload
    out = os.path.join(work, "disk.img")
    with open(out, "wb") as f:
        f.write(disk)
    return out


def subprocess_run(args):
    import subprocess
    subprocess.run(args, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def count_near(px, w, h, rgb, tol=20, step=1):
    tr, tg, tb = rgb
    n = 0
    for y in range(0, h, step):
        for x in range(0, w, step):
            r, g, b = bt.pixel(px, w, x, y)
            if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
                n += 1
    return n


def bbox(px, w, h, rgb, tol=20):
    tr, tg, tb = rgb
    x0, y0, x1, y1 = w, h, -1, -1
    for y in range(h):
        for x in range(w):
            r, g, b = bt.pixel(px, w, x, y)
            if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
                if x < x0:
                    x0 = x
                if x > x1:
                    x1 = x
                if y < y0:
                    y0 = y
                if y > y1:
                    y1 = y
    return (x0, y0, x1, y1)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float,
                    default=float(os.environ.get("FERRUM_BOOT_TIMEOUT", "240")),
                    help="boot/in-guest window; raise it on a contended TCG "
                         "host via FERRUM_BOOT_TIMEOUT")
    ap.add_argument("--browser-elf", default="",
                    help="optional current browser ELF to inject as /disk/bin/browser")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    os.makedirs(BUILD, exist_ok=True)
    work = tempfile.mkdtemp(prefix="ferrum-native-")
    log = []
    shots = []
    failures = []

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    # Host-side preflight: the live userlib/rt memops blocks must pass the
    # exhaustive equality/overlap/page-boundary gate before QEMU is booted.
    try:
        rc = mo.run(quiet=True)
    except Exception as exc:  # noqa: BLE001
        note(f"  FAIL  host memops preflight: {type(exc).__name__}: {exc}")
        failures.append("host memops preflight")
    else:
        if rc == 0:
            note("  PASS  host memops (memcpy/memmove/memset/memcmp/strlen, both copies)")
        else:
            note("  FAIL  host memops preflight")
            failures.append("host memops preflight")

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    files = [(PAGE, "/engine.html")]
    browser_cmd = b"/bin/browser"
    if args.browser_elf:
        files.append((args.browser_elf, "/bin/browser"))
        browser_cmd = b"/disk/bin/browser"
    disk = inject(args.image, work, files)
    a = SimpleNamespace(
        image=disk, qemu=args.qemu, timeout=args.timeout, http_port=0, kvm=False, net=False
    )
    sess = bt.Session(a, machine="pc", disk=disk)
    try:
        note(f"booting native engine page: {PAGE}")
        sess.start()
        note(f"  serial: {sess.serial_path}")
        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        if b"KERNEL PANIC" in boot:
            raise Fail("kernel panic during boot")
        note("boot prompt seen")
        sess.serial.type_text(b"run " + browser_cmd + b" file:///disk/engine.html\n", delay=0.012)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        jsline = sess.read_line_after(b"[browserjs] ", timeout=60)
        note("engine log: " + jsline.decode("latin-1", "replace").strip())
        text = bytes(sess.serial.transcript).decode("latin-1", "replace")
        title = re.search(r"\btitle=([^\r\n]+)", text)
        check(title is not None and title.group(1).strip() == f"NATIVE-OK {EXPECTED_PASS}",
              f"page title is NATIVE-OK {EXPECTED_PASS}")
        check("scripts=2" in text and "errors=0" in text,
              "native engine executed both inline scripts with zero errors")
        check("NATIVE FAIL" not in text, "page reports no failed DOM/CSS/JS checks")
        m = re.search(r"NATIVE SUMMARY (\d+)/(\d+) fail=(\d+)", text)
        check(m is not None, "page emitted a native engine summary")
        if m:
            got, total, bad = (int(m.group(1)), int(m.group(2)), int(m.group(3)))
            note(f"  summary {got}/{total} fail={bad}")
            check(got == EXPECTED_PASS and total == EXPECTED_PASS and bad == 0,
                  f"native checks {EXPECTED_PASS}/{EXPECTED_PASS} passed")
        for marker in (
            "NATIVE PASS timer",
            "NATIVE PASS input-event",
            "NATIVE PASS key-event",
            "NATIVE PASS event-click-program",
        ):
            if marker in text:
                check(True, marker.replace("NATIVE PASS ", "js marker "))
            else:
                check(False, marker.replace("NATIVE PASS ", "js marker "))

        # Delayed timer must run on the browser event-loop tick.  On TCG the
        # 300 ms timer can fire while the page is still loading, before the
        # `[browser]` line is emitted; the transcript then already contains the
        # marker.  Accept that, but never accept a missing marker.
        text = bytes(sess.serial.transcript).decode("latin-1", "replace")
        if "NATIVE PASS timer-delayed" in text:
            timer_line = b"NATIVE PASS timer-delayed"
        else:
            timer_line = sess.serial.read_until(b"NATIVE PASS timer-delayed", timeout=30)
        text = bytes(sess.serial.transcript).decode("latin-1", "replace")
        check(b"NATIVE PASS timer-delayed" in timer_line or
              b"NATIVE PASS timer-delayed" in text,
              "delayed timer executed after the initial paint")

        png, w, h, px = sess.screenshot("browser-native", settle=1.4)
        shots.append(png)
        st = bt.stats(px, w, h)
        note(f"  screenshot {png} {w}x{h} colors={st['colors']} bright={st['bright']}")
        check(st["colors"] > 30 and st["bright"] > 100, "native page is painted with text/colour")
        for name, rgb, minimum in (
            ("flex red", COLOR_RED, 200),
            ("flex green", COLOR_GREEN, 200),
            ("flex blue", COLOR_BLUE, 200),
            ("paint box", COLOR_PAINT, 1000),
        ):
            n = count_near(px, w, h, rgb, tol=18, step=1)
            note(f"  {name} pixels={n}")
            check(n >= minimum, f"{name} rendered")

        rb = bbox(px, w, h, COLOR_RED, tol=18)
        gb = bbox(px, w, h, COLOR_GREEN, tol=18)
        bb = bbox(px, w, h, COLOR_BLUE, tol=18)
        note(f"  flex bboxes red={rb} green={gb} blue={bb}")
        check(rb[2] >= 0 and gb[2] >= 0 and bb[2] >= 0, "all three flex items visible")
        if rb[2] >= 0 and gb[2] >= 0 and bb[2] >= 0:
            check(rb[0] < gb[0] < bb[0], "flex row places items left-to-right")
            check(abs(rb[1] - gb[1]) <= 12 and abs(gb[1] - bb[1]) <= 12,
                  "flex row items share a row")

        # A real pointer click on the anchor.  Its native listener calls
        # preventDefault(), so the browser must not navigate to about:blank.
        links = re.findall(
            rb"\[browserlink\] (\d+) (-?\d+) (-?\d+) (\d+) (\d+) href=([^\r\n]+)",
            bytes(sess.serial.transcript),
        )
        ev = next((l for l in links if l[5].strip() == b"about:blank"), None)
        check(ev is not None, "real-click anchor is exposed in the layout")
        if ev is not None:
            ix, iy, iw, ih = (int(v) for v in ev[1:5])
            geom = re.search(rb"\[browsergeom\] (\d+)x(\d+) viewport@(-?\d+),(-?\d+),(-?\d+),(-?\d+)",
                             bytes(sess.serial.transcript))
            vy = int(geom.group(4)) if geom else 72
            vh = int(geom.group(6)) if geom else h - vy
            # If a future page grows the anchor past the viewport, scroll it
            # into view with real PageDown keys (the browser's own binding:
            # 4/5 of the viewport per press) and click its post-scroll spot.
            scroll = 0
            guard = 0
            while vy + iy + ih // 2 - scroll > vy + vh - 20 and guard < 12:
                sess.monitor.key("pgdn")
                time.sleep(1.0)
                scroll += max(64, vh * 4 // 5)
                guard += 1
            target = (ix + iw // 2, vy + iy + ih // 2 - scroll)
            note(f"  clicking real-click anchor at {target[0]},{target[1]} "
                 f"(scroll={scroll})")
            d = bt.Driver(sess, note)
            d.w, d.h, d.px = w, h, px
            d.expect = (w // 2, h // 2)
            d.move_abs(target[0], target[1])
            sess.click_abs(target[0], target[1], w, h)
            hit = sess.serial.read_until(b"NATIVE PASS real-click", timeout=20)
            check(b"NATIVE PASS real-click" in hit, "real pointer click dispatched to native listener")
            time.sleep(0.6)
            tail = sess.serial.drain(0.4)
            check(b"url=about:blank" not in tail, "preventDefault() suppressed link navigation")
            png2, w2, h2, px2 = sess.screenshot("browser-native-click", settle=0.8)
            shots.append(png2)
            diff = bt.region_diff(
                px, px2, w2, h2, (0, vy + iy + ih, w2, min(h2, vy + iy + 140))
            )
            note(f"  click changed pixels={diff}")
            check(diff > 20, "click listener visibly changed the page")

        sess.serial.send(b"\x11")
        end = sess.serial.read_until(b"ferrum:/#", timeout=30)
        check(b"exited (0)" in end, "Ctrl+Q exited the browser with status 0")
    except Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        try:
            if sess.serial:
                sess.serial.drain(0.2)
        except Exception:
            pass
        sess.stop()
        try:
            text = "\n".join(log) + "\n"
            if sess.serial:
                text += "\n--- serial transcript ---\n"
                text += bytes(sess.serial.transcript).decode("latin-1", "replace")
            with open(os.path.join(BUILD, "browser-native-test.log"), "w") as f:
                f.write(text)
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
    note(f"log: {os.path.join(BUILD, 'browser-native-test.log')}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
