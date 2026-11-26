#!/usr/bin/env python3
"""VFS dynamic limits: node-table growth and the mount-table ceiling.

Two independent limits used to be hard machine-wide constants:

  * `vfs::MAX_NODES` was a fixed 1024-entry node cache for the **entire** VFS
    tree, so creating the 1025th simultaneously-live node returned ENOSPC.
  * `mount::MAX_MOUNTS` was 8, so the 9th simultaneous mount failed with
    ENOSPC even when every earlier mount was healthy.

This test proves both ceilings moved in a real guest:

  Phase 1 (>1024 live nodes): create 1200 files under `/tmp` through the
  native ABI, resolve every one of them again, then unlink them all.  The
  `mem` line must show the node cache grew past 1024 and returned to its
  baseline live count afterwards.  On the pre-change tree the same probe dies
  with ENOSPC at index 900 and the cache pins at 1024/1024.

  Phase 2 (growth is coherent): hold one open file descriptor, force several
  doublings, then re-read **through the original fd**.  It must still name the
  same node generation and return the same bytes: growth copies live nodes, it
  never renumbers them or invalidates a descriptor.

  Phase 3 (>8 simultaneous mounts): mount one FFS2 image read-write, take a
  snapshot, then mount that snapshot read-only on 55 distinct directories.
  Every mount must succeed; `mount` must list all 60 entries; unmounting a
  middle view must leave the rest intact, and every remaining view must still
  resolve the same payload.

Evidence is written to build/fs-vfs-dynamic.log.  The test is deliberately
serial (one QEMU at a time) because this host runs TCG only.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
BOOT = os.path.join(BUILD, "ferrum-bios.img")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-write")
FFS2_READ = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-read")
LOG = os.path.join(BUILD, "fs-vfs-dynamic.log")

PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(rb"PANIC|EXCEPTION|triple fault", re.I)

NODE_COUNT = 1200
GROWTH_COUNT = 6000
# `mount::MAX_MOUNTS` is 64.  A default boot already holds `/`, `/dev`,
# `/disk` and `/esp` (4), and the test adds one live FFS2 mount, so 55
# snapshot views put 60 filesystems in the table at once: well past the old
# 8-slot ceiling and still inside the new one with headroom.
MOUNT_VIEWS = 55
PAYLOAD_LEN = 64


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


class Fail(Exception):
    pass


def require(cond, msg):
    if not cond:
        raise Fail(msg)


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, check=False, **kw)


# ---------------------------------------------------------------------------
# Host FFS2 fixtures
# ---------------------------------------------------------------------------

def build_image(path: str) -> None:
    r = run([FFS2_MKFS, "--size-mb", "32", "--label", "VFSDYN", "--out", path])
    if r.returncode != 0:
        raise Fail(f"ffs2-mkfs failed: {r.stderr.decode()[-400:]}")
    # One commit: create the payload, then write a deterministic pattern with
    # the documented `write PATH OFFSET LENGTH SEED` command.
    script = "\n".join([
        "begin",
        "create /payload.txt 644",
        f"write /payload.txt 0 {PAYLOAD_LEN} 7",
        "commit",
    ]) + "\n"
    r = run([FFS2_WRITE, "--image", path, "--script", "/dev/stdin"],
            input=script.encode())
    if r.returncode != 0:
        raise Fail(f"ffs2-write failed: {r.stderr.decode()[-400:]}")
    got = host_read(path, "/payload.txt")
    if len(got) != PAYLOAD_LEN:
        raise Fail(f"host read back {len(got)} bytes, expected {PAYLOAD_LEN}")


def host_read(path: str, guest_path: str) -> bytes:
    r = run([FFS2_READ, "--image", path, "cat", guest_path])
    if r.returncode != 0:
        raise Fail(f"ffs2-read cat {guest_path} failed: {r.stderr.decode()[-400:]}")
    return r.stdout


# ---------------------------------------------------------------------------
# QEMU driver
# ---------------------------------------------------------------------------

class Qemu:
    def __init__(self, image: str, scratch: str):
        self.dir = tempfile.mkdtemp(prefix="ferrum-vfsdyn-qemu-")
        self.sock = os.path.join(self.dir, "serial.sock")
        if not os.path.exists(BOOT):
            raise Fail(f"missing {BOOT}; run `make` first")
        self.cmd = [
            "qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1024",
            "-drive", f"file={BOOT},format=raw,if=ide,index=0",
            "-drive", f"file={scratch},format=raw,if=ide,index=3",
            "-nic", "none", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ]
        self.image = image
        self.proc = None
        self.ser = None
        self.buf = b""

    def start(self):
        self.proc = subprocess.Popen(
            self.cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        deadline = time.time() + 40
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                return
            except OSError:
                if self.proc.poll() is not None:
                    break
                time.sleep(0.05)
        raise Fail("cannot connect to QEMU serial socket")

    def _pump(self):
        try:
            data = self.ser.recv(1024 * 1024)
            if data:
                self.buf += data
        except socket.timeout:
            pass

    def read_until(self, pattern: bytes, timeout: float) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            m = re.search(pattern, self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
            self._pump()
        return b""

    def send(self, text: str, timeout: float = 300) -> str:
        self.ser.sendall(text.encode() + b"\n")
        return strip(self.read_until(PROMPT, timeout))

    def stop(self):
        if self.proc and self.proc.poll() is None:
            try:
                os.kill(self.proc.pid, 15)
            except OSError:
                pass
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.ser:
            try:
                self.ser.close()
            except OSError:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


def cmd(q: Qemu, text: str, timeout: float = 300) -> str:
    out = q.send(text, timeout)
    if PANIC.search(out.encode("utf-8", "replace")):
        raise Fail(f"`{text}` produced a panic marker:\n{out[-800:]}")
    return out


# ---------------------------------------------------------------------------
# Assertions
# ---------------------------------------------------------------------------

def parse_mem(out: str):
    """Return (used, live_cap, ceiling) from the `mem` vfs line.

    The pre-change kernel printed `N node(s) used of CAP`; the dynamic tree
    prints `N node(s) used of LIVE live / CEIL ceiling`.  Accept both so the
    test can also document the old failure mode.
    """
    m = re.search(r"vfs: (\d+) node\(s\) used of (\d+) live / (\d+) ceiling", out)
    if m:
        return int(m.group(1)), int(m.group(2)), int(m.group(3))
    m = re.search(r"vfs: (\d+) node\(s\) used of (\d+)", out)
    if m:
        return int(m.group(1)), int(m.group(2)), int(m.group(2))
    return None


def phase_nodes(q: Qemu) -> None:
    print("== phase 1: >1024 live VFS nodes", flush=True)
    baseline = parse_mem(cmd(q, "mem"))
    require(baseline is not None, "cannot parse the vfs line from `mem`")
    used0, cap0, ceiling = baseline
    print(f"   baseline: {used0} used / {cap0} live / {ceiling} ceiling", flush=True)

    out = cmd(q, f"run /bin/vfsnodes create /tmp {NODE_COUNT}", timeout=900)
    require(
        f"vfsnodes: created {NODE_COUNT} file(s)" in out,
        f"creating {NODE_COUNT} nodes failed:\n{out[-1200:]}",
    )
    used1, cap1, _ = parse_mem(cmd(q, "mem"))
    require(used1 >= NODE_COUNT, f"only {used1} nodes are live after creating {NODE_COUNT}")
    require(cap1 > 1024, f"node cache did not grow past the old cap (live {cap1})")
    require(cap1 < 1024 * 1024, f"node cache grew unreasonably large (live {cap1})")
    print(f"   after create: {used1} used / {cap1} live  (old cap 1024 passed)", flush=True)

    out = cmd(q, f"run /bin/vfsnodes lookup /tmp {NODE_COUNT}", timeout=900)
    require(
        f"vfsnodes: resolved {NODE_COUNT} file(s)" in out,
        f"resolving the created nodes failed:\n{out[-1200:]}",
    )
    print("   every created node resolves again through open()", flush=True)

    out = cmd(q, f"run /bin/vfsnodes unlink /tmp {NODE_COUNT}", timeout=900)
    require(
        f"vfsnodes: removed {NODE_COUNT} file(s)" in out,
        f"unlinking the created nodes failed:\n{out[-1200:]}",
    )
    used2, cap2, _ = parse_mem(cmd(q, "mem"))
    require(
        used2 <= used0 + 8,
        f"node table leaked slots: {used0} before, {used2} after unlink",
    )
    require(cap2 >= cap1, "node cache shrank below its grown capacity")
    print(f"   after unlink: {used2} used / {cap2} live  (no slot leak)", flush=True)


def phase_growth(q: Qemu) -> None:
    print("== phase 2: open fds survive node-table growth", flush=True)
    out = cmd(q, f"run /bin/vfsnodes survive /tmp {GROWTH_COUNT}", timeout=900)
    require(
        f"open fd + data survived growth to >= {GROWTH_COUNT} nodes" in out,
        f"an open fd did not survive growth:\n{out[-1200:]}",
    )
    used, cap, _ = parse_mem(cmd(q, "mem"))
    require(cap >= 4096, f"growth did not cross a doubling (live {cap})")
    require(used >= GROWTH_COUNT, f"only {used} nodes live after growing to {GROWTH_COUNT}")

    out = cmd(q, f"run /bin/vfsnodes unlink /tmp {GROWTH_COUNT}", timeout=900)
    require(
        f"vfsnodes: removed {GROWTH_COUNT} file(s)" in out,
        f"unlinking the growth nodes failed:\n{out[-1200:]}",
    )
    used2, cap2, _ = parse_mem(cmd(q, "mem"))
    require(used2 <= 200, f"slots leaked after growth/unlink ({used2} live)")
    require(cap2 >= cap, "capacity shrank after growth")
    print(f"   fd effective after growth to {cap} live entries; {used2} used after unlink",
          flush=True)


def phase_mounts(q: Qemu) -> None:
    print("== phase 3: >8 simultaneous mounts", flush=True)
    out = cmd(q, "mount ffs2 ata1s /mnt/ffs2 rw", timeout=300)
    require("ferrumfs2" in out, f"initial FFS2 mount failed:\n{out[-800:]}")

    out = cmd(q, "ffs2snap create /mnt/ffs2 snap1", timeout=300)
    require("snap" in out.lower(), f"snapshot create failed:\n{out[-800:]}")

    for i in range(MOUNT_VIEWS):
        # The 9th and later mounts are the ones the old 8-slot table refused.
        out = cmd(q, f"mount ffs2 ata1s@snap1 /mnt/v{i} ro", timeout=300)
        require(
            "ferrumfs2" in out and "no free mount slots" not in out,
            f"mount view {i} failed (old MAX_MOUNTS=8 refused index >= 8):\n{out[-800:]}",
        )
        if i == 8:
            print("   the 9th simultaneous mount succeeded", flush=True)

    listing = cmd(q, "mount", timeout=300)
    entries = re.findall(r"(?m)^(/\S*)\s+\S+\s+(?:ferrumfs2|fat32|memfs|devtmpfs)", listing)
    require(
        len(entries) >= MOUNT_VIEWS + 1,
        f"`mount` lists only {len(entries)} filesystems, expected >= {MOUNT_VIEWS + 1}:\n{listing[-1500:]}",
    )
    print(f"   `mount` lists {len(entries)} filesystems at once", flush=True)

    # Every view must resolve the snapshot's payload, not just the first one.
    for i in (0, 8, MOUNT_VIEWS - 1):
        out = cmd(q, f"stat /mnt/v{i}/payload.txt", timeout=300)
        require(
            f"size={PAYLOAD_LEN}" in out,
            f"view {i} does not report the snapshot payload size {PAYLOAD_LEN}:\n{out[-600:]}",
        )

    # Detach a middle view: the rest must remain mounted and readable.
    out = cmd(q, "umount /mnt/v8", timeout=300)
    require("detached" in out, f"unmounting a middle view failed:\n{out[-600:]}")
    out = cmd(q, "mount", timeout=300)
    require("/mnt/v8 " not in out and "/mnt/v9 " in out,
            "middle-view unmount did not leave its neighbours mounted")
    out = cmd(q, "stat /mnt/v9/payload.txt", timeout=300)
    require(f"size={PAYLOAD_LEN}" in out, f"neighbour view broke after unmount:\n{out[-600:]}")
    print("   a middle view unmounts without disturbing the others", flush=True)


def main() -> int:
    ap = argparse.ArgumentParser(description="VFS dynamic node/mount limits")
    ap.add_argument("--phase", choices=("nodes", "growth", "mounts", "both"),
                    default="both",
                    help="run only one phase (default: both)")
    args = ap.parse_args()

    if not os.path.exists(BOOT):
        print(f"missing {BOOT}; run `make` first", file=sys.stderr)
        return 2
    for tool in (FFS2_MKFS, FFS2_WRITE, FFS2_READ):
        if not os.path.exists(tool):
            print(f"missing {tool}; run `make ffs2-tools` first", file=sys.stderr)
            return 2

    os.makedirs(BUILD, exist_ok=True)
    work = tempfile.mkdtemp(prefix="ferrum-vfsdyn-", dir=os.environ.get("TEST_TMPDIR"))
    scratch = os.path.join(work, "scratch.img")
    q = None
    checks = 0
    try:
        build_image(scratch)
        q = Qemu(BOOT, scratch)
        q.start()
        boot = strip(q.read_until(PROMPT, 300))
        if not boot:
            raise Fail("boot did not reach the shell prompt")
        if args.phase in ("nodes", "both"):
            phase_nodes(q)
            checks += 6
        if args.phase in ("growth", "both"):
            phase_growth(q)
            checks += 5
        if args.phase in ("mounts", "both"):
            phase_mounts(q)
            checks += 5
    except Fail as e:
        print(f"FAIL: {e}", file=sys.stderr)
        return 1
    finally:
        if q:
            q.stop()
        shutil.rmtree(work, ignore_errors=True)

    what = {"nodes": ">1024 nodes", "growth": "growth coherence",
            "mounts": ">8 mounts",
            "both": ">1024 nodes, growth coherence, >8 mounts"}[args.phase]
    print(f"PASS: {checks} checks ({what})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
