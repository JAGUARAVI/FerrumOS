#!/usr/bin/env python3
"""Focused crash/kill proof for the grouped-commit package transaction.

The guest ``/bin/txnprobe`` begins a native ``SYS_FS_TXN`` batch, writes 40
files, prints a marker and then sleeps without calling ``fs_txn_end``.  The
harness hard-kills QEMU at that point (no clean shutdown, no final FFS2
publish), extracts the data partition and requires the *previous* superblock
generation to be selected and strict fsck to pass.  The baseline file written
before the batch must still be readable; the staged post-crash files must not
be visible.

It then reboots the same image and proves:

  * the volume mounts and ``SYS_FS_TXN`` can be taken again;
  * a process that exits inside a batch publishes its writes (task-exit path);
  * a background process killed with SIGKILL publishes its writes and the
    next ``SYS_FS_TXN`` begin returns 0 (kill path, no stuck group commit).

Usage:
    python3 tests/toolchain/ffs2_txn_crash_test.py [--keep] [--mem 2048]
"""

from __future__ import annotations

import argparse
import os
import re
import signal
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, HERE)

import guest_pkg_test as g  # noqa: E402

FFS2_BIN = os.path.join(ROOT, "ffs2", "bin")
FSCK = os.path.join(FFS2_BIN, "fsck.ffs2")
READ = os.path.join(FFS2_BIN, "ffs2-read")
GEN = re.compile(r"superblock: selected slot \d+ \((?:primary|backup)\) "
                 r"sequence \d+ generation (\d+)")


class Fail(Exception):
    pass


def run(cmd: list[str], what: str) -> subprocess.CompletedProcess:
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       text=True)
    if p.returncode != 0:
        raise Fail(f"{what} failed ({p.returncode}):\n{p.stdout[-4000:]}")
    return p


def ensure_boot_image() -> None:
    """Rebuild the toolchain boot image when it predates the kernel/loaders."""
    deps = [os.path.join(BUILD, n) for n in
            ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img")]
    for dep in deps:
        if not os.path.exists(dep):
            raise Fail(f"missing {dep}; run make")
    newest = max(os.path.getmtime(d) for d in deps)
    if (os.path.exists(g.BOOT)
            and os.path.getmtime(g.BOOT) >= newest):
        return
    print(f"txn-crash: rebuilding {g.BOOT} from the current kernel", flush=True)
    run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", deps[1], "--stage2", deps[2], "--kernel", deps[0],
         "--efi", deps[3], "--out", g.BOOT, "--size-mb", "256"],
        "mkdisk boot image")
    run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
         "--image", g.BOOT, "--kernel", deps[0], "--esp", deps[3],
         "--size-mb", "256"], "fix_layout boot image")


def fsck(image: str) -> str:
    p = run([FSCK, "--check", "--image", image], "fsck.ffs2 --check")
    return p.stdout


def generation(image: str) -> int:
    p = run([READ, "--image", image, "super"], "ffs2-read super")
    m = GEN.search(p.stdout)
    if not m:
        raise Fail(f"cannot parse selected superblock generation:\n{p.stdout}")
    return int(m.group(1))


def reader(image: str, *args: str) -> str:
    p = run([READ, "--image", image, *args], f"ffs2-read {' '.join(args)}")
    return p.stdout


def reader_bytes(image: str, *args: str) -> bytes:
    p = subprocess.run([READ, "--image", image, *args],
                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if p.returncode != 0:
        raise Fail(f"ffs2-read {' '.join(args)} failed ({p.returncode}):\n"
                   f"{p.stderr.decode('utf-8', 'replace')[-4000:]}")
    return p.stdout


def listing(image: str, path: str = "/txn") -> list[str]:
    out = reader(image, "ls", path)
    names = []
    for line in out.splitlines():
        cols = line.split()
        if len(cols) >= 3 and cols[2] in ("file", "dir"):
            name = cols[0]
            if name not in (".", ".."):
                names.append(name)
    return names


def wait_prompt(s: g.Session, timeout: float = 600.0) -> bytes:
    out = s.serial.read_until(g.PROMPT, timeout)
    s.transcript.extend(out)
    return out


def boot(mode: str, work: str, mem: int) -> tuple[g.Session, bytes]:
    s = g.Session(mode, work, mem)
    s.start()
    boot_out = s.serial.read_until(g.PROMPT, 900)
    s.transcript.extend(boot_out)
    if b"FerrumOS" not in boot_out:
        raise Fail(f"{mode}: kernel did not boot")
    g.setup_volumes(s)
    return s, boot_out


def builtin(s: g.Session, cmd: str, limit: float = 300.0) -> bytes:
    """Run a shell builtin (no `run:` exit-status line) and drain to prompt."""
    s.serial.send(cmd)
    out = s.serial.read_until(g.PROMPT, limit)
    s.transcript.extend(out)
    return out


def shell(s: g.Session, cmd: str, limit: float = 300.0,
          markers: list[str] | None = None) -> bytes:
    s.serial.send(cmd)
    out = s.serial.read_until(g.PROMPT, limit)
    s.transcript.extend(out)
    text = out.decode("utf-8", "replace")
    if "run: error" in text or "linux: spawn error" in text:
        raise Fail(f"spawn error for {cmd}:\n{text[-2000:]}")
    m = g.RUN_EXIT.search(text)
    if not m:
        raise Fail(f"no exit status for {cmd}:\n{text[-3000:]}")
    if m.group(1) != "0":
        raise Fail(f"command failed ({m.group(1)}): {cmd}\n{text[-3000:]}")
    for marker in markers or []:
        if marker not in text:
            raise Fail(f"missing marker {marker!r} for {cmd}:\n"
                       f"{text[-3000:]}")
    return out


def sync(s: g.Session) -> None:
    s.serial.send("sync")
    out = s.serial.read_until(g.PROMPT, 300)
    s.transcript.extend(out)


def ffs2stat(s: g.Session) -> dict[str, int]:
    out = builtin(s, "ffs2stat /disk", 120).decode("utf-8", "replace")
    m = re.search(r"ffs2stat: gen=(\d+) seq=(\d+) total=(\d+) free=(\d+) "
                  r"dirty=(\d+) pending=(\d+) commits=(\d+)", out)
    if not m:
        raise Fail(f"cannot parse ffs2stat output:\n{out[-2000:]}")
    keys = ("gen", "seq", "total", "free", "dirty", "pending", "commits")
    return {k: int(v) for k, v in zip(keys, m.groups())}


def shutdown(s: g.Session) -> None:
    s.serial.send("shutdown")
    s.serial.read_until(b"", 30)


def kill_qemu(s: g.Session) -> None:
    s.proc.send_signal(signal.SIGKILL)
    s.proc.wait(timeout=30)


def check_absent(image: str, paths: list[str]) -> None:
    names = set(listing(image))
    present = [p for p in paths if p in names]
    if present:
        raise Fail(f"post-crash files became visible: {present}; "
                   f"listing={sorted(names)}")


def expect_files(image: str, paths: list[str]) -> None:
    names = set(listing(image))
    missing = [p for p in paths if p not in names]
    if missing:
        raise Fail(f"published files missing: {missing}; "
                   f"listing={sorted(names)}")


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--mem", type=int, default=2048)
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args(argv[1:])
    work = tempfile.mkdtemp(prefix="ferrum-txn-crash-",
                            dir=os.environ.get("TEST_TMPDIR") or "/tmp")
    passed = False
    results: list[str] = []
    s: g.Session | None = None
    try:
        ensure_boot_image()
        g.build_target()
        # ---- 1. baseline, then a hard power cut inside the batch ----
        s, _ = boot("bios", work, a.mem)
        st_pre = ffs2stat(s)
        if st_pre["pending"] != 0 or st_pre["dirty"] != 0:
            raise Fail(f"fresh mount is not quiescent: {st_pre}")
        shell(s, "run /bin/txnprobe baseline /disk/txn", 300,
              ["TXNPROBE BASELINE ok=1"])
        sync(s)
        st_ready = ffs2stat(s)
        pre = g.host_extract_fs(g.TARGET, work)
        fsck(pre)
        gen_pre = generation(pre)
        results.append(f"pre-batch generation {gen_pre}, "
                       f"free={st_ready['free']} blocks, "
                       f"commits={st_pre['commits']}")

        s.serial.send("run /bin/txnprobe crash /disk/txn 40")
        out = s.serial.read_until(b"TXNPROBE CRASH-READY wrote=40", 1200)
        s.transcript.extend(out)
        if b"TXNPROBE CRASH-READY wrote=40" not in out:
            raise Fail(f"crash probe did not reach the marker:\n"
                       f"{out[-3000:]!r}")
        time.sleep(3)  # let the last ATA DMA complete; no flush is issued
        kill_qemu(s)
        s.stop()
        s = None

        post = g.host_extract_fs(g.TARGET, work)
        fsck(post)
        gen_post = generation(post)
        if gen_post != gen_pre:
            raise Fail(f"power cut selected generation {gen_post}, expected "
                       f"the previous durable generation {gen_pre}")
        baseline = reader_bytes(post, "cat", "/txn/baseline.txt")
        if len(baseline) != 512 or baseline[0] != 0x5A:
            raise Fail(f"baseline content changed after the power cut: "
                       f"{len(baseline)} bytes, first={baseline[:1]!r}")
        check_absent(post, [f"staged-{i}.bin" for i in range(40)])

        # ---- 2. remount; normal exit and SIGKILL both publish ----
        s, _ = boot("bios", work, a.mem)
        st_remount = ffs2stat(s)
        if st_remount["gen"] != gen_pre or st_remount["pending"] != 0:
            raise Fail(f"remount did not select the durable generation: "
                       f"{st_remount}, expected gen={gen_pre}")
        leaked = st_ready["free"] - st_remount["free"]
        results.append(
            f"power cut: generation {gen_post} selected, strict fsck clean, "
            f"baseline visible, 40 staged files absent, free blocks "
            f"{st_ready['free']}->{st_remount['free']} "
            f"(delta {leaked})")
        shell(s, "run /bin/txnprobe begin", 120,
              ["TXNPROBE begin=0", "TXNPROBE end=0"])
        shell(s, "run /bin/txnprobe exit /disk/txn 3", 300,
              ["TXNPROBE EXIT wrote=3"])
        shell(s, "run /bin/txnprobe begin", 120, ["TXNPROBE begin=0"])

        # The kernel monitor's `spawn` starts a native task without waiting;
        # `kill` then exercises the external sched::kill path, which must
        # release the task's batch before the slot is reaped.
        s.serial.send("spawn /bin/txnprobe hold /disk/txn 4")
        hold = s.serial.read_until(b"TXNPROBE HOLD pid=", 300)
        s.transcript.extend(hold)
        pid_tail = s.serial.read_until(b"wrote=4", 60)
        s.transcript.extend(pid_tail)
        text = (hold + pid_tail).decode("utf-8", "replace")
        m = re.search(r"TXNPROBE HOLD pid=(\d+) wrote=4", text)
        if not m:
            raise Fail(f"spawned hold probe did not report a pid:\n"
                       f"{text[-3000:]}")
        pid = int(m.group(1))
        s.serial.send(f"kill {pid}")
        kill_out = s.serial.read_until(b"kill: signaled", 300)
        s.transcript.extend(kill_out)
        if b"kill: signaled" not in kill_out:
            raise Fail(f"kill did not signal the hold probe:\n"
                       f"{kill_out[-2000:]!r}")
        s.serial.read_until(g.PROMPT, 60)
        shell(s, "run /bin/txnprobe begin", 120, ["TXNPROBE begin=0"])
        shell(s, "run /bin/txnprobe exit /disk/txn 2", 300,
              ["TXNPROBE EXIT wrote=2"])
        st_live = ffs2stat(s)
        if st_live["pending"] != 0 or st_live["dirty"] != 0:
            raise Fail(f"mount left in group-commit mode after exit/kill: "
                       f"{st_live}")
        if st_live["commits"] <= st_remount["commits"]:
            raise Fail(f"exit/kill publications did not run a durable commit: "
                       f"{st_remount['commits']} -> {st_live['commits']}")
        sync(s)
        shutdown(s)
        s.stop()
        s = None

        final = g.host_extract_fs(g.TARGET, work)
        fsck(final)
        gen_final = generation(final)
        if gen_final <= gen_pre:
            raise Fail(f"exit/kill publications did not advance the durable "
                       f"generation ({gen_pre} -> {gen_final})")
        expect_files(final, [f"staged-{i}.bin" for i in range(3)]
                     + [f"staged-{i}.bin" for i in range(4)]
                     + [f"staged-{i}.bin" for i in range(2)])
        results.append(
            f"exit/kill: generation {gen_pre} -> {gen_final}, strict fsck "
            "clean, staged writes published, SYS_FS_TXN available again")
        print("TXN-CRASH: " + "\nTXN-CRASH: ".join(results), flush=True)
        print("TXN-CRASH: PASS", flush=True)
        passed = True
    except Fail as exc:
        print(f"TXN-CRASH: FAIL: {exc}", flush=True)
    finally:
        if s is not None:
            s.stop()
        if not a.keep:
            import shutil
            shutil.rmtree(work, ignore_errors=True)
    return 0 if passed else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
