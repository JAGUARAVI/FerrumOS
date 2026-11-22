#!/usr/bin/env python3
"""svcd service-supervisor gate (BIOS + UEFI).

Boots disposable copies of the two hybrid images with fixture files injected
into the FerrumFS2 data partition:

  /svcdummy     tests/svcd/dummy.rs, a real native service
  /svcd.conf    five services: native respawn/once, a long-lived holder,
                a log-flooding service, and one Linux-ABI service
  /bad.conf     nine services, proving the eight-service bound
  /linux-hello  the existing static Linux ABI fixture

The test then drives the native `svc` line-protocol CLI against the running
`svcd`, and checks real lifecycle state from `STATUS`/`LIST` output plus the
serial markers printed by the supervisor.  It is not a mock: services are
spawned with SYS_SPAWN_EX / SYS_SPAWN_LINUX, write to their own log files, and
are reaped with SYS_WAIT_STATUS / SYS_WAIT.

Evidence logs: build/svcd-bios.log and build/svcd-uefi.log.
"""
from __future__ import annotations

import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
DUMMY_SRC = os.path.join(ROOT, "tests", "svcd", "dummy.rs")
DUMMY_ELF = os.path.join(BUILD, "svcd-dummy.elf")
LINUX_FIXTURE = os.path.join(ROOT, "compat", "artifacts", "linux-hello")
FFS2_WRITE = os.path.join(ROOT, "ffs2", "bin", "ffs2-write")

CONFIG = """# svcd test fixture
service alpha native respawn /disk/svcdummy tick 1
service once native once /disk/svcdummy tick 100
service hold native respawn /disk/svcdummy hold
service noisy native once /disk/svcdummy spam 200
service lx linux once /disk/linux-hello
"""

BAD_CONFIG = "# nine services; the supervisor bound is eight\n" + "".join(
    f"service bad{i} native once /disk/svcdummy hold\n" for i in range(9)
)

CASES = """sleep:1
run /bin/svcd /disk/nope.conf
expect:SVCD-CONFIG-ERROR missing or unreadable config
expect:exited \\(2\\)
run /bin/svcd /disk/bad.conf
expect:SVCD-CONFIG-ERROR line=10
expect:exited \\(2\\)
spawn /bin/svcd /disk/svcd.conf
sleep:8
run /bin/svc ping
expect:PONG
sleep:5
run /bin/svc list
expect:alpha (running|restarting)
expect:once exited
expect:hold running
expect:noisy exited
expect:lx exited
run /bin/svc status alpha
expect:name=alpha .*restarts=[1-9]
run /bin/svc status once
expect:state=exited pid=0 .*restarts=0 starts=1 exits=1
run /bin/svc status noisy
expect:log_truncated=1
run /bin/svc status lx
expect:state=exited pid=0 .*last_exit=0
run /bin/svc status hold
expect:state=running .*starts=1
run /bin/svc stop alpha
expect:OK stop requested
sleep:1
run /bin/svc status alpha
expect:state=stopped pid=0
sleep:1
run /bin/svc status alpha
expect:state=stopped pid=0
run /bin/svc list
expect:alpha stopped
run /bin/svc stop hold
expect:OK stop requested
sleep:1
run /bin/svc status hold
expect:state=stopped pid=0
run /bin/svc start hold
expect:OK start requested
sleep:1
run /bin/svc status hold
expect:state=running .*starts=2
run /bin/svc restart hold
expect:OK restart requested
sleep:1
run /bin/svc status hold
expect:state=running .*starts=3
run /bin/svc status nope
expect:ERR unknown service
expect:exited \\(1\\)
run /bin/svc start ../../etc/passwd
expect:usage: svc
expect:exited \\(2\\)
cat /tmp/svcd/alpha.log
expect:\\[svcd\\] start name=alpha
expect:SVC-DUMMY name=alpha
cat /tmp/svcd/once.log
expect:SVC-DUMMY name=once
cat /tmp/svcd/lx.log
expect:hello from a static Linux ELF
expect:\\[svcd\\] exit name=lx code=0
stat /tmp/svcd/noisy.log
expect:size=[0-9]+
run /bin/svc shutdown
expect:OK shutdown
sleep:1
echo SVC-PS-BEGIN
ps
echo SVC-PS-END
"""

REQUIRED = [
    ("SVCD-CONFIG-ERROR missing or unreadable config", "missing config is rejected"),
    ("SVCD-CONFIG-ERROR line=10", "the 8-service config bound is enforced"),
    ("SVCD-CONFIG path=/disk/svcd.conf services=5", "five services parsed"),
    ("SVCD-READY socket=/run/svcd.sock", "control socket is ready"),
    ("SVCD-START name=alpha pid=", "respawn service spawned"),
    ("SVCD-START name=once pid=", "once service spawned"),
    ("SVCD-START name=hold pid=", "holder service spawned"),
    ("SVCD-START name=noisy pid=", "log-flood service spawned"),
    ("SVCD-START name=lx pid=", "Linux-ABI service spawned"),
    ("SVCD-START name=alpha pid=", "alpha respawned"),
    ("SVCD-SERVICE-EXIT name=once code=0 sig=0 state=exited",
     "once service exited intentionally and was not respawned"),
    ("SVCD-SERVICE-EXIT name=lx code=0 sig=0 state=exited",
     "Linux-ABI service exited cleanly"),
    ("SVCD-SERVICE-EXIT name=hold code=143 sig=15 state=stopped",
     "STOP terminates hold with SIGTERM"),
    ("SVCD-SHUTDOWN stops=", "shutdown stopped running services"),
    ("SVCD-EXIT services=5 zombies=0 live=0",
     "clean exit with no zombie or leaked children"),
    ("PONG", "control socket answers PING"),
    ("OK stop requested", "STOP accepted"),
    ("OK start requested", "START accepted"),
    ("OK restart requested", "RESTART accepted"),
    ("OK shutdown", "SHUTDOWN accepted"),
    ("ERR unknown service", "unknown service names are refused"),
    ("usage: svc", "invalid/path-traversal name is rejected by the CLI"),
    ("SVC-DUMMY name=alpha", "native service wrote to its log"),
    ("SVC-DUMMY name=once", "once service wrote to its log"),
    ("hello from a static Linux ELF", "Linux service wrote to its log"),
    ("SVC-PS-BEGIN", "post-shutdown ps marker"),
    ("SVC-PS-END", "post-shutdown ps marker"),
]


class Failure(Exception):
    pass


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def build_dummy() -> None:
    rustc = os.environ.get("RUSTC", "rustc")
    if shutil.which(rustc) is None:
        raise Failure("rustc not found on PATH (needed for tests/svcd/dummy.rs)")
    os.makedirs(BUILD, exist_ok=True)
    cmd = [
        rustc,
        "--edition", "2021",
        "--crate-type", "bin",
        "--target", "x86_64-unknown-linux-gnu",
        "-C", "opt-level=2",
        "-C", "panic=abort",
        "-C", "debuginfo=0",
        "-C", "strip=debuginfo",
        "-C", "codegen-units=1",
        "-C", "relocation-model=static",
        "-C", "code-model=large",
        "-C", "no-redzone=yes",
        "-C", "force-frame-pointers=no",
        "-C", f"link-arg=-T{os.path.join(ROOT, 'user', 'user.ld')}",
        "-C", "link-arg=-nostdlib",
        "-C", "link-arg=-no-pie",
        "-C", "link-arg=-Wl,--no-dynamic-linker",
        "-C", "link-arg=-Wl,--build-id=none",
        "-C", "link-arg=-Wl,-z,noexecstack",
        "-C", "link-arg=-Wl,--gc-sections",
        "-o", DUMMY_ELF,
        DUMMY_SRC,
    ]
    r = run(cmd, cwd=ROOT)
    if r.returncode != 0:
        raise Failure(f"dummy service build failed:\n{r.stdout}{r.stderr}")
    if not os.path.exists(DUMMY_ELF) or os.path.getsize(DUMMY_ELF) == 0:
        raise Failure("dummy service build produced no ELF")


def find_ffs2_partition(image: str) -> tuple[int, int]:
    with open(image, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512:
        raise Failure(f"{image}: short MBR")
    for i in range(4):
        e = mbr[446 + i * 16:446 + (i + 1) * 16]
        ptype = e[4]
        lba = struct.unpack_from("<I", e, 8)[0]
        sectors = struct.unpack_from("<I", e, 12)[0]
        if ptype == 0x99 and lba and sectors:
            return lba * 512, sectors * 512
    raise Failure(f"{image}: no MBR type 0x99 FerrumFS2 partition")


def copy_file(src: str, dst: str) -> None:
    r = run(["cp", "--sparse=always", src, dst])
    if r.returncode != 0:
        shutil.copyfile(src, dst)


def prepare_image(src: str, dst: str, conf: str, bad_conf: str) -> None:
    if not os.path.exists(src):
        raise Failure(f"missing boot image {src}")
    if not os.path.exists(FFS2_WRITE):
        raise Failure(f"missing {FFS2_WRITE}; run `make ffs2-tools`")
    if not os.path.exists(LINUX_FIXTURE):
        raise Failure(f"missing {LINUX_FIXTURE}; run `make image`")

    copy_file(src, dst)
    off, size = find_ffs2_partition(dst)
    part = os.path.join(BUILD, "svcd-part.img")
    with open(dst, "rb") as fin, open(part, "wb") as fout:
        fin.seek(off)
        left = size
        while left:
            chunk = fin.read(min(1 << 20, left))
            if not chunk:
                raise Failure(f"{dst}: short FerrumFS2 partition")
            fout.write(chunk)
            left -= len(chunk)

    conf_path = os.path.join(BUILD, "svcd.conf")
    bad_path = os.path.join(BUILD, "svcd-bad.conf")
    with open(conf_path, "w", encoding="ascii") as f:
        f.write(conf)
    with open(bad_path, "w", encoding="ascii") as f:
        f.write(bad_conf)
    script_path = os.path.join(BUILD, "svcd-write.script")
    with open(script_path, "w", encoding="ascii") as f:
        f.write("\n".join([
            "create /svcdummy 0755",
            f"writefile /svcdummy 0 {DUMMY_ELF}",
            "create /svcd.conf 0644",
            f"writefile /svcd.conf 0 {conf_path}",
            "create /bad.conf 0644",
            f"writefile /bad.conf 0 {bad_path}",
            "create /linux-hello 0755",
            f"writefile /linux-hello 0 {LINUX_FIXTURE}",
            "commit",
            "",
        ]))
    r = run([FFS2_WRITE, "--image", part, "--script", script_path], cwd=ROOT)
    if r.returncode != 0:
        raise Failure(f"ffs2-write fixture injection failed:\n{r.stdout}{r.stderr}")

    with open(part, "rb") as fin, open(dst, "r+b") as fout:
        fout.seek(off)
        left = size
        while left:
            chunk = fin.read(min(1 << 20, left))
            if not chunk:
                raise Failure("short modified FerrumFS2 partition")
            fout.write(chunk)
            left -= len(chunk)
    os.unlink(part)


def run_one(mode: str, base_image: str, log: str) -> tuple[bool, str]:
    if not os.path.exists(base_image):
        return False, f"missing image {base_image}"
    image = os.path.join(BUILD, f"svcd-{mode}.img")
    serial_log = os.path.join(BUILD, f"svcd-{mode}-serial.log")
    try:
        prepare_image(base_image, image, CONFIG, BAD_CONFIG)
    except Failure as exc:
        return False, f"{mode}: {exc}"

    with tempfile.NamedTemporaryFile("w", suffix=".txt", delete=False) as f:
        f.write(CASES)
        cases = f.name
    try:
        cmd = [
            sys.executable,
            os.path.join(ROOT, "tools", "test_qemu.py"),
            "--image", image,
            "--mode", mode,
            "--commands", cases,
            "--timeout", "300",
            "--settle-quiet", "0.50",
            "--settle-limit", "10.0",
            "--log", log,
            "--serial-log", serial_log,
        ]
        try:
            proc = subprocess.run(
                cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=1200,
            )
        except subprocess.TimeoutExpired:
            return False, f"{mode}: timeout"
        out = proc.stdout or ""
        try:
            with open(log, "r", errors="replace") as lf:
                text = lf.read()
        except OSError:
            text = ""
        try:
            with open(serial_log, "r", errors="replace") as lf:
                serial = lf.read()
        except OSError:
            serial = text
        if proc.returncode != 0:
            return False, f"{mode}: harness exit {proc.returncode}\n{out[-3000:]}"
        if "RESULT: PASS" not in out:
            return False, f"{mode}: harness RESULT not PASS\n{out[-3000:]}"

        bad_markers = [
            "SVCD-FAIL", "SVCD-SPAWN-FAIL", "SVCD-STOP-FAIL", "PANIC", "panic",
            "EXCEPTION", "triple fault",
        ]
        for marker in bad_markers:
            if marker in serial:
                lines = [ln for ln in serial.splitlines() if marker in ln]
                return False, f"{mode}: failure marker {marker}: {lines[:5]}"

        missing = [desc for marker, desc in REQUIRED if marker not in serial]
        if missing:
            return False, f"{mode}: missing markers: {missing}"

        # Parse every STATUS key=value line emitted by the CLI.
        statuses: dict[str, list[dict[str, str]]] = {}
        for m in re.finditer(r"^name=(\S+) (.*)$", text, re.MULTILINE):
            fields: dict[str, str] = {"name": m.group(1)}
            for k, v in re.findall(r"(\w+)=(\S+)", m.group(2)):
                fields[k] = v
            statuses.setdefault(m.group(1), []).append(fields)

        def need(name: str, count: int = 1) -> list[dict[str, str]]:
            got = statuses.get(name, [])
            if len(got) < count:
                raise Failure(f"{mode}: expected {count} STATUS {name}, got {len(got)}")
            return got

        alpha = need("alpha", 3)
        if not any(f["state"] in ("running", "restarting") and int(f["restarts"]) >= 1
                   for f in alpha):
            raise Failure(f"{mode}: alpha never showed an automatic respawn: {alpha}")
        stopped = [f for f in alpha if f["state"] == "stopped"]
        if len(stopped) < 2:
            raise Failure(f"{mode}: alpha did not stay stopped after STOP: {alpha}")
        if stopped[-1]["restarts"] != stopped[-2]["restarts"]:
            raise Failure(f"{mode}: alpha restarted after STOP: {stopped}")

        once = need("once", 1)
        if not all(f["state"] == "exited" and f["restarts"] == "0"
                   and f["starts"] == "1" and f["exits"] == "1" for f in once):
            raise Failure(f"{mode}: once service state is wrong: {once}")

        noisy = need("noisy", 1)[-1]
        if noisy.get("log_truncated") != "1":
            raise Failure(f"{mode}: noisy log was not truncated: {noisy}")
        if int(noisy.get("log_bytes", "999999")) > 8192:
            raise Failure(f"{mode}: noisy log_bytes exceeds cap: {noisy}")

        lx = need("lx", 1)[-1]
        if lx["state"] != "exited" or lx.get("last_exit") != "0":
            raise Failure(f"{mode}: Linux service state is wrong: {lx}")

        hold = need("hold", 4)
        starts = [f["starts"] for f in hold if f["state"] == "running"]
        if "1" not in starts or "2" not in starts or "3" not in starts:
            raise Failure(f"{mode}: hold START/RESTART starts count wrong: {hold}")

        # A STOP must cancel the pending respawn: no alpha start after the
        # first stop acknowledgement.
        stop_at = serial.find("OK stop requested")
        if stop_at < 0:
            raise Failure(f"{mode}: no STOP acknowledgement")
        if "SVCD-START name=alpha" in serial[stop_at:]:
            raise Failure(f"{mode}: alpha respawned after STOP")

        # Exactly one spawn for once/noisy/lx proves the once policy.
        for name in ("once", "noisy", "lx"):
            n = len(re.findall(rf"^SVCD-START name={name} ", serial, re.MULTILINE))
            if n != 1:
                raise Failure(f"{mode}: {name} spawned {n} times, expected 1")

        # Alpha's log must show at least two supervisor starts (initial + auto).
        if len(re.findall(r"^\[svcd\] start name=alpha ", serial, re.MULTILINE)) < 2:
            raise Failure(f"{mode}: alpha log does not show a respawn")

        # Bounded log file on disk (the supervisor may have truncated it).
        sizes = [int(x) for x in re.findall(
            r"stat: /tmp/svcd/noisy\.log .*?size=(\d+)", serial)]
        if not sizes or max(sizes) > 8192:
            raise Failure(f"{mode}: noisy.log size is not bounded: {sizes}")

        # The post-shutdown ps block must not contain supervisor children and
        # must not show a zombie.  The kernel shell itself remains (ksh).
        begin = serial.find("SVC-PS-BEGIN")
        end = serial.find("SVC-PS-END", begin + 1)
        if begin < 0 or end < 0:
            raise Failure(f"{mode}: post-shutdown ps markers missing")
        ps_block = serial[begin:end]
        for name in ("svcdummy", "svcd", "zombie"):
            if name in ps_block:
                raise Failure(f"{mode}: leaked task in ps after shutdown: {name}")

        return True, (
            f"{mode}: PASS ({len(REQUIRED)} markers, lifecycle assertions, "
            f"{os.path.basename(log)}, {os.path.basename(serial_log)})")
    except Failure as exc:
        return False, str(exc)
    finally:
        os.unlink(cases)


def main() -> int:
    try:
        build_dummy()
    except Failure as exc:
        print(f"SVCD: FAIL ({exc})")
        return 1
    failures = 0
    for mode, image in (
        ("bios", os.path.join(BUILD, "ferrum-bios.img")),
        ("uefi", os.path.join(BUILD, "ferrum-uefi.img")),
    ):
        log = os.path.join(BUILD, f"svcd-{mode}.log")
        ok, msg = run_one(mode, image, log)
        print(("PASS " if ok else "FAIL ") + msg)
        if ok:
            print(f"  log: {log}")
        else:
            failures += 1
    if failures:
        print(f"SVCD: FAIL ({failures} firmware target(s))")
        return 1
    print(f"SVCD: PASS (BIOS + UEFI, {len(REQUIRED)} markers and lifecycle assertions each)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
