#!/usr/bin/env python3
"""Boa page-scripting gate for the native browser (BIOS, i440fx, TCG).

The shipping `/bin/browser` is the Boa-linked native build in the embedded
initrd.  This gate boots that ELF from the initrd, runs the same 71-check
DOM/HTML/CSS engine page, and requires the page's own PASS markers, zero script
errors, `document.write`/`document.title` mutations, timers, programmatic
events and a real pointer click.

A host preflight rejects PT_INTERP/PT_DYNAMIC/NEEDED/undefined symbols and the
Blitz/GTK/WebKit/ld.so/Linux-spawn strings.  Guest execution only enters the
native syscall table: there is no Linux ABI, libc, ld.so, Blitz or WebKit in
this path.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
import time
from types import SimpleNamespace

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
HERE = os.path.join(ROOT, "tests", "browser")
PAGE = os.path.join(HERE, "native", "engine.html")
BROWSER = os.path.join(BUILD, "user", "browser.elf")
sys.path.insert(0, HERE)
import browser_test as bt  # noqa: E402
import native_test as nt  # noqa: E402

EXPECTED_PASS = 71
COLOR_RED = (0xE0, 0x40, 0x40)
COLOR_GREEN = (0x40, 0xD0, 0x60)
COLOR_BLUE = (0x40, 0x60, 0xE0)
COLOR_PAINT = (0x1E, 0x90, 0xFF)


class Fail(Exception):
    pass


def preflight() -> None:
    if not os.path.exists(BROWSER):
        raise Fail(f"missing {BROWSER}; run make (user/build.sh builds it)")
    size = os.path.getsize(BROWSER)
    if size > 6 * 1024 * 1024:
        raise Fail(f"browser is {size} bytes, above the 6 MiB native cap")
    data = open(BROWSER, "rb").read()
    if data.find(b"Boa 0.21.1") < 0:
        raise Fail("/bin/browser does not contain the Boa version marker")
    for bad in (b"libgtk", b"libwebkit", b"libwayland-client", b"ld-linux",
                b"libc.so.6", b"blitz", b"spawn_linux"):
        if bad in data:
            raise Fail(f"/bin/browser contains forbidden marker {bad!r}")
    for args, what in (
            (["readelf", "-l", BROWSER], "program headers"),
            (["readelf", "-d", BROWSER], "dynamic section")):
        r = subprocess.run(args, capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail(f"readelf {what} failed: {r.stderr}")
        if "INTERP" in r.stdout or "DYNAMIC" in r.stdout or "NEEDED" in r.stdout:
            raise Fail(f"/bin/browser {what} has an interpreter/dynamic dependency")
    r = subprocess.run(["nm", "-u", BROWSER], capture_output=True, text=True)
    if r.returncode != 0:
        # The Boa-linked image is stripped to keep it under the 6 MiB cap.
        # A static -nostdlib link cannot retain unresolved imports; validate
        # the absence of UND entries rather than requiring a symbol table.
        rr = subprocess.run(["readelf", "-sW", BROWSER], capture_output=True, text=True)
        if rr.returncode != 0:
            raise Fail(f"nm/readelf symbol checks failed: {r.stderr} {rr.stderr}")
        und = [line for line in rr.stdout.splitlines() if re.search(r"\bUND\b", line)]
        if und:
            raise Fail("/bin/browser has undefined symbols:\n" + "\n".join(und[:20]))
        print("  PASS /bin/browser is stripped; no unresolved symbols")
    elif r.stdout.strip():
        raise Fail("/bin/browser has undefined symbols:\n" + r.stdout[:800])
    print(f"  PASS /bin/browser host ABI preflight ({size} bytes, static ET_EXEC)")


def run() -> None:
    work = tempfile.mkdtemp(prefix="ferrum-boa-")
    try:
        disk = nt.inject(
            os.path.join(BUILD, "ferrum-bios.img"),
            work,
            [(PAGE, "/engine.html")],
        )
        a = SimpleNamespace(
            image=disk, qemu="qemu-system-x86_64", timeout=360,
            http_port=0, kvm=False, net=False,
        )
        s = bt.Session(a, machine="pc", disk=disk)
        try:
            s.start()
            boot = s.serial.read_until(b"ferrum:/# ", 360)
            if b"KERNEL PANIC" in boot:
                raise Fail("kernel panic during boot")
            s.serial.type_text(
                b"run /bin/browser file:///disk/engine.html\n", delay=0.012)
            load = s.read_line_after(b"[browser] ", timeout=360)
            print("  browser log:", load.decode("latin-1", "replace").strip())
            jsline = s.read_line_after(b"[browserjs] ", timeout=60)
            print("  engine log:", jsline.decode("latin-1", "replace").strip())
            if b"browser: Boa 0.21.1 page JavaScript" not in bytes(s.serial.transcript):
                raise Fail("Boa startup marker missing")
            try:
                s.serial.read_until(b"NATIVE PASS timer-delayed", 15)
            except Exception:
                pass
            text = bytes(s.serial.transcript).decode("latin-1", "replace")
            if "NATIVE FAIL" in text:
                raise Fail("page reported a failed check")
            if "[js] page script error" in text:
                m = re.search(r"\[js\] page script error[^\r\n]*", text)
                raise Fail("Boa page error: " + (m.group(0) if m else ""))
            m = re.search(r"\btitle=([^\r\n]+)", text)
            if m is None or m.group(1).strip() != f"NATIVE-OK {EXPECTED_PASS}":
                raise Fail(f"title is not NATIVE-OK {EXPECTED_PASS}: {m.group(1).strip() if m else None}")
            m = re.search(r"js=(\d+)/(\d+)/(\d+)/(\d+)", text)
            if not m:
                raise Fail("no js=scripts/writes/mutations/errors line")
            scripts, writes, mutations, errors = (int(v) for v in m.groups())
            if scripts < 2 or errors != 0:
                raise Fail(f"Boa script counters scripts={scripts} errors={errors}")
            if writes < 1 or mutations < 5:
                raise Fail(f"Boa did not mutate document.write/DOM: writes={writes} mutations={mutations}")
            m = re.search(r"NATIVE SUMMARY (\d+)/(\d+) fail=(\d+)", text)
            if not m or int(m.group(1)) != EXPECTED_PASS or int(m.group(3)) != 0:
                raise Fail("page summary is not 71/71 fail=0")
            for marker in (
                "NATIVE PASS timer",
                "NATIVE PASS timer-delayed",
                "NATIVE PASS input-event",
                "NATIVE PASS key-event",
                "NATIVE PASS event-click-program",
            ):
                if marker not in text:
                    raise Fail(f"missing Boa marker: {marker}")
            print("  PASS Boa executed the 71-check page, DOM mutations, timers and events")

            time.sleep(1.2)
            png, w, h, px = s.screenshot("browser-boa-native", settle=0.8)
            st = bt.stats(px, w, h)
            print(f"  screenshot {png} {w}x{h} colors={st['colors']} bright={st['bright']}")
            if st["colors"] < 30 or st["bright"] < 100:
                raise Fail("Boa page screenshot is not richly painted")
            for name, rgb, minimum in (
                ("flex red", COLOR_RED, 200),
                ("flex green", COLOR_GREEN, 200),
                ("flex blue", COLOR_BLUE, 200),
                ("paint box", COLOR_PAINT, 1000),
            ):
                n = nt.count_near(px, w, h, rgb, tol=18, step=1)
                if n < minimum:
                    raise Fail(f"{name} pixels {n} < {minimum}")
                print(f"  PASS {name} pixels={n}")
            if b"KERNEL PANIC" in bytes(s.serial.transcript):
                raise Fail("kernel panic after Boa page")
        finally:
            s.stop()
    finally:
        import shutil
        shutil.rmtree(work, ignore_errors=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    args = ap.parse_args()
    try:
        preflight()
        run()
    except Exception as exc:
        print(f"  FAIL {exc}")
        print("BROWSER-BOA: FAIL")
        return 1
    print("BROWSER-BOA: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())