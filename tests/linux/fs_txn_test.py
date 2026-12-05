#!/usr/bin/env python3
"""Focused gate: Linux-ABI grouped FFS2 commit + /proc/ffs2stat.

Boots a disposable copy of the shipped BIOS image, reads `/proc/ffs2stat`,
runs the Linux-ABI `fs_txn_probe` twice (a normal batch and a batch left open
at process exit), and re-runs it to prove the mount accepted a new batch.  The
probe itself verifies every written byte and asserts a bounded commit count.

This is the fast regression for the kernel change that lets a Linux task own a
`SYS_FS_TXN` grouped commit (it was native-ABI only), so one burst of file
writes publishes one FFS2 generation instead of one per write.

Usage:
    python3 tests/linux/fs_txn_test.py [--image build/ferrum-bios.img]
        [--probe build/fstxnprobe] [--keep]
"""
from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "browser"))
import browser_test as bt  # noqa: E402
import img_test as it  # noqa: E402


class Fail(Exception):
    pass


def build_probe(out: str) -> str:
    src = os.path.join(ROOT, "tests", "linux", "fs_txn_probe.c")
    r = subprocess.run(["gcc", "-static", "-O2", "-no-pie", src, "-o", out],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("gcc failed: " + (r.stderr or r.stdout).strip())
    return out


def wait_for(sess, needles, timeout=300.0, since=None):
    """Wait until any needle appears in serial output *after* `since`.

    `since` is a transcript length captured before the command was typed; a
    needle from an earlier command must not satisfy the wait.  Returns only
    the new text.
    """
    if since is None:
        since = len(sess.serial.transcript)
    end = time.time() + timeout
    while time.time() < end:
        # Serial.transcript only records bytes consumed by read_until; a raw
        # socket poll leaves them in `buf`.  Drain into both.
        sess.serial.drain(0.2)
        text = bytes(sess.serial.transcript[since:]).decode("latin-1",
                                                             "replace")
        for n in needles:
            if n in text:
                return text
        time.sleep(0.3)
    sess.serial.drain(0.2)
    return bytes(sess.serial.transcript[since:]).decode("latin-1", "replace")


def stat_output(sess, timeout=120.0) -> str:
    """Run the --stat probe and return its serial output (or "")."""
    for _ in range(3):
        off = len(sess.serial.transcript)
        sess.serial.type_text(b"linux /disk/bin/fstxnprobe --stat\n",
                              delay=0.012)
        text = wait_for(sess, ["FFS2STAT-OK", "FFS2STAT-FAIL", "NETDEV-FAIL"],
                        timeout, since=off)
        if "FFS2STAT-OK" in text or "FFS2STAT-FAIL" in text:
            return text
        time.sleep(0.5)
    return ""


def stat_row(sess, timeout=120.0) -> str:
    """Run the --stat probe and return its latest FFS2STAT row (or "")."""
    text = stat_output(sess, timeout)
    return (re.findall(r"FFS2STAT mount=[^\r\n]*", text) or [""])[-1]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--probe", default=os.path.join(BUILD, "fstxnprobe"))
    ap.add_argument("--timeout", type=float, default=600.0)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    failures: list[str] = []

    def check(cond: bool, msg: str):
        print(("  PASS  " if cond else "  FAIL  ") + msg, flush=True)
        if not cond:
            failures.append(msg)

    work = tempfile.mkdtemp(prefix="ferrum-fstxn-")
    try:
        if not os.path.exists(args.image):
            raise Fail(f"missing image: {args.image}; run make")
        probe = build_probe(args.probe)
        disk = it.inject_files(args.image, [(probe, "/bin/fstxnprobe")], work)
        a = type("A", (), {"image": disk, "qemu": "qemu-system-x86_64",
                           "timeout": args.timeout, "http_port": 0,
                           "kvm": False, "net": False})()
        sess = bt.Session(a, machine="pc", disk=disk)
        # Session.start() copies `disk or args.image`; keep the injected
        # image as the boot source explicitly.
        sess.disk = disk
        try:
            print(f"booting {args.image} (i440fx, FFS2)", flush=True)
            sess.start()
            boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
            if b"KERNEL PANIC" in boot:
                raise Fail("kernel panic during boot")
            print("boot prompt seen", flush=True)

            # /proc is the Linux ABI's procfs surface (Linux tasks see it
            # without a guest mount); the kernel shell reads it through a
            # short Linux-ABI reader.  `cat` from the shell would look in the
            # VFS root, where /proc is not a mount.
            row_text = stat_output(sess)
            row = (re.findall(r"FFS2STAT mount=[^\r\n]*", row_text)
                   or [""])[-1]
            print(f"  /proc/ffs2stat: {row or '<none>'}", flush=True)
            check(bool(row), "/proc/ffs2stat reports a FerrumFS2 mount")
            # The ffs2stat kind must not alias /proc/net/dev: reading both in
            # one probe call proves neither shadows the other.
            check("NETDEV-OK" in row_text,
                  "/proc/net/dev still resolves next to /proc/ffs2stat")
            check("batching=0" in row,
                  "no grouped transaction is open before the probe")
            m = re.search(r"mount=\d+ point=(\S+) generation=(\d+) "
                          r"sequence=(\d+)", row)
            check(m is not None, "/proc/ffs2stat has mount/point/generation")
            seq0 = int(m.group(3)) if m else -1
            check("point=/disk" in row, "/proc/ffs2stat names the /disk mount")

            off = len(sess.serial.transcript)
            sess.serial.type_text(b"linux /disk/bin/fstxnprobe\n",
                                  delay=0.012)
            text = wait_for(sess, ["TXN-OK", "TXN-FAIL", "TXN-SKIP"], 600,
                            since=off)
            print("  probe: " + " | ".join(
                ln for ln in text.splitlines()
                if ln.startswith("TXN-")), flush=True)
            for marker in ("TXN-BEGIN", "TXN-WROTE", "TXN-END",
                           "TXN-DURABLE", "TXN-GROUPED", "TXN-SECOND",
                           "TXN-OK"):
                check(marker in text, f"probe printed {marker}")
            gm = re.search(r"TXN-GROUPED ok commits=(\d+) writes=(\d+)", text)
            if gm:
                print(f"  grouped: {gm.group(1)} commit(s) for "
                      f"{gm.group(2)} writes", flush=True)
                check(int(gm.group(1)) <= 2,
                      "batch published a bounded number of generations")
            # The exit record is emitted by the scheduler after the process
            # returns; the probe's own TXN-OK is the program result and the
            # exit line is the ABI's.  Wait on the same `since` window, which
            # still contains the probe's output.
            exit_text = wait_for(sess, ["exited (0)"], 120, since=off)
            check(re.search(r"linux: pid \d+ exited \(0\)", exit_text) is not None,
                  "probe exited 0")

            last_row = stat_row(sess)
            m = re.search(r"sequence=(\d+)", last_row)
            if m and seq0 >= 0:
                # Informational: the two --stat readers themselves create a
                # file, so the observed sequence growth includes their
                # commits.  The probe's own TXN-GROUPED delta above is the
                # authoritative grouping measurement.
                print(f"  sequence {seq0} -> {m.group(1)} "
                      f"(+{int(m.group(1)) - seq0}, includes the stat "
                      "readers)", flush=True)
            check("batching=0" in last_row,
                  "mount left group-commit mode")

            # A batch left open at exit must be published by the kernel and
            # released, and the mount must accept a new one afterwards.
            off = len(sess.serial.transcript)
            sess.serial.type_text(b"linux /disk/bin/fstxnprobe --exit-open\n",
                                  delay=0.012)
            text = wait_for(sess, ["TXN-EXIT-OPEN", "TXN-FAIL"], 600,
                            since=off)
            check("TXN-EXIT-OPEN" in text, "probe left a batch open at exit")
            # Wait for the kernel to reap/publish the open batch before the
            # first stat read; the scheduler release runs at exit.
            wait_for(sess, ["linux: pid"], 20, since=len(sess.serial.transcript))
            time.sleep(2.0)
            last_row = ""
            for _ in range(40):
                last_row = stat_row(sess)
                if "batching=0" in last_row:
                    break
                time.sleep(1.0)
            check("batching=0" in last_row,
                  "kernel published the batch of the exited process")
            off = len(sess.serial.transcript)
            sess.serial.type_text(b"linux /disk/bin/fstxnprobe\n",
                                  delay=0.012)
            text = wait_for(sess, ["TXN-OK", "TXN-FAIL"], 600, since=off)
            check("TXN-OK" in text,
                  "mount accepts a new grouped transaction afterwards")

            if b"KERNEL PANIC" in bytes(sess.serial.transcript):
                check(False, "no kernel panic")
            sess.serial.send(b"shutdown\n")
            try:
                sess.serial.read_until(b"poweroff", timeout=30)
            except Exception:
                pass
            with open(os.path.join(BUILD, "fs-txn-test.log"), "w") as f:
                f.write(bytes(sess.serial.transcript).decode("latin-1",
                                                            "replace"))
        finally:
            sess.stop()
    except Fail as e:
        check(False, f"focused gate failed: {e}")
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            print(f"kept: {work}")
    print()
    if failures:
        print(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            print(f"  - {f}")
        return 1
    print("RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
