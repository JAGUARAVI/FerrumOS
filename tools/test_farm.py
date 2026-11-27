#!/usr/bin/env python3
"""Adaptive FerrumOS test farm.

Distributes a test target across the available hosts by probing each host's
current load, free memory and KVM availability, then adding a per-host,
per-target average-runtime heuristic learned from previous runs.

Hosts are declared in ``tools/test-hosts.json`` (optional) or default to the
three machines this project uses:

  local    the machine running this script (TCG unless /dev/kvm exists)
  ubuntu   a small 2-core BIOS runner (TCG)
  jaguar   16-core KVM desktop, used for QEMU runs only by default

Remote hosts need only Python 3, QEMU and rsync; the prebuilt image and the
serial harness are synced before a run.  The harness is invoked with a small
QEMU wrapper that adds ``-accel kvm`` when the host has /dev/kvm, so a test
that takes tens of minutes under TCG finishes in a minute or two on KVM.

Usage:
  tools/test_farm.py --list
  tools/test_farm.py --target test-bios
  tools/test_farm.py --target test-bios --target test-uefi --jobs 2
  tools/test_farm.py --target test-bios --dry-run
  tools/test_farm.py --target test-bios --host local
  tools/test_farm.py --target test-bios --no-heuristic

The state file (``~/.cache/ferrum-farm/state.json``) records per-host/per-target
average runtimes and the last result; it is safe to delete.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STATE = Path(os.environ.get("FERRUM_FARM_STATE",
                            Path.home() / ".cache" / "ferrum-farm" / "state.json"))
HOSTS_FILE = ROOT / "tools" / "test-hosts.json"

# Targets that run through tools/test_qemu.py against one prebuilt image.
SERIAL_TARGETS = {
    "test-bios": ("build/ferrum-bios.img", "bios"),
    "test-uefi": ("build/ferrum-uefi.img", "uefi"),
}
# Memory a guest needs, in MiB, by mode.  The harness default is 1024 MiB.
GUEST_MEM = {"bios": 1024, "uefi": 1024, "firefox": 2048}


@dataclass
class Host:
    name: str
    ssh: str | None
    cores: int
    mem_mb: int
    workdir: str
    allow_build: bool = False
    kvm: bool = False
    # Filled by probe().
    load1: float = 0.0
    avail_mb: int = 0
    reachable: bool = True
    error: str = ""
    probe_s: float = 0.0

    @property
    def remote(self) -> bool:
        return self.ssh is not None


def default_hosts() -> list[Host]:
    local = Host(
        name="local",
        ssh=None,
        cores=os.cpu_count() or 1,
        mem_mb=0,
        workdir=str(ROOT),
        allow_build=True,
        kvm=os.path.exists("/dev/kvm"),
    )
    return [
        local,
        Host("ubuntu", "ubuntu@100.79.59.35", 2, 3000, "~/ferrum-run"),
        Host("jaguar", "jaguar@100.116.115.73", 16, 14000,
             "/tmp/ferrum-run", allow_build=False, kvm=True),
    ]


def load_hosts() -> list[Host]:
    if HOSTS_FILE.exists():
        try:
            data = json.loads(HOSTS_FILE.read_text())
            return [Host(**h) for h in data["hosts"]]
        except Exception as e:  # pragma: no cover - a bad config is a real error
            print(f"test_farm: ignoring {HOSTS_FILE}: {e}", file=sys.stderr)
    return default_hosts()


def ssh_cmd(host: Host, command: str) -> list[str]:
    return ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=6",
            "-o", "StrictHostKeyChecking=no", host.ssh, command]


def run(cmd: list[str], timeout: float = 30) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, timeout=timeout)


def probe(host: Host) -> Host:
    """Fill load1/avail_mb/kvm/reachable from the host itself."""
    t0 = time.time()
    if not host.remote:
        try:
            load = float(Path("/proc/loadavg").read_text().split()[0])
        except OSError:
            load = 0.0
        host.load1 = load
        try:
            mem = {}
            for line in Path("/proc/meminfo").read_text().splitlines():
                k, v = line.split(":", 1)
                mem[k] = int(v.split()[0])
            host.avail_mb = mem.get("MemAvailable", 0) // 1024
        except OSError:
            host.avail_mb = host.mem_mb
        host.kvm = os.path.exists("/dev/kvm")
        host.reachable = True
        host.probe_s = time.time() - t0
        return host
    cmd = (
        "cat /proc/loadavg; "
        "awk '/MemAvailable/ {print $2}' /proc/meminfo; "
        "test -e /dev/kvm && echo KVM || echo NOKVM; "
        "nproc"
    )
    try:
        p = run(ssh_cmd(host, cmd), timeout=12)
        if p.returncode != 0:
            host.reachable = False
            host.error = (p.stderr or p.stdout).strip()[-200:]
            return host
        lines = [l.strip() for l in p.stdout.splitlines() if l.strip()]
        host.load1 = float(lines[0].split()[0]) if lines else 0.0
        host.avail_mb = int(lines[1]) // 1024 if len(lines) > 1 else host.mem_mb
        host.kvm = len(lines) > 2 and lines[2] == "KVM"
        if len(lines) > 3:
            host.cores = int(lines[3])
        host.reachable = True
    except Exception as e:
        host.reachable = False
        host.error = str(e)[-200:]
    host.probe_s = time.time() - t0
    return host


def load_state() -> dict:
    try:
        return json.loads(STATE.read_text())
    except Exception:
        return {}


def save_state(state: dict) -> None:
    STATE.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE.with_suffix(".tmp")
    tmp.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n")
    tmp.replace(STATE)


def target_mem(target: str) -> int:
    image, mode = SERIAL_TARGETS.get(target, (None, "bios"))
    return GUEST_MEM.get(mode, 1024)


def score(host: Host, target: str, state: dict, use_heuristic: bool) -> float:
    """Lower is better.  load/core dominates; KVM halves it; memory and the
    learned runtime add penalties so a busy host with a bad history loses."""
    if not host.reachable:
        return float("inf")
    need = target_mem(target) + 512  # leave the host room to breathe
    if host.avail_mb and host.avail_mb < need:
        return float("inf")
    load_per_core = host.load1 / max(1, host.cores)
    s = load_per_core
    if host.kvm:
        s *= 0.5
    if host.avail_mb:
        s += max(0.0, (need - host.avail_mb) / max(1, need)) * 4.0
    if use_heuristic:
        rec = state.get(host.name, {}).get(target)
        if rec and rec.get("runs", 0) > 0:
            s += min(2.0, rec.get("avg_s", 0.0) / 600.0)
    if not host.allow_build and target not in SERIAL_TARGETS:
        # Remote hosts can only run the prebuilt serial harness unless they
        # have a full build tree.
        return float("inf")
    return s


def pick_hosts(hosts: list[Host], targets: list[str], jobs: int,
               state: dict, use_heuristic: bool) -> list[tuple[str, Host]]:
    """Greedy assignment: each target goes to the currently least-loaded host
    that can run it, with a virtual-load bump after each assignment so a second
    target does not pile onto the same machine."""
    available = [h for h in hosts if h.reachable]
    assignment: list[tuple[str, Host]] = []
    virtual: dict[str, float] = {h.name: 0.0 for h in available}
    for target in targets:
        best = None
        best_score = float("inf")
        for h in available:
            base = score(h, target, state, use_heuristic)
            s = base + virtual[h.name]
            if s < best_score:
                best_score, best = s, h
        if best is None:
            assignment.append((target, None))
            continue
        assignment.append((target, best))
        virtual[best.name] += 0.5
    return assignment


def qemu_wrapper(host: Host, tmpdir: Path) -> Path:
    """A wrapper that adds -accel kvm (and -cpu host) when the guest args do
    not already choose an accelerator."""
    path = tmpdir / "qemu-ferrum"
    path.write_text(
        "#!/bin/sh\n"
        "args=\"\"\n"
        "have_accel=0\n"
        "for a in \"$@\"; do\n"
        "  case \"$a\" in -accel|accel=*|-enable-kvm) have_accel=1;; esac\n"
        "done\n"
        "if [ \"$have_accel\" = 0 ] && [ -e /dev/kvm ]; then\n"
        "  exec /usr/bin/qemu-system-x86_64 -accel kvm -cpu host \"$@\"\n"
        "fi\n"
        "exec /usr/bin/qemu-system-x86_64 \"$@\"\n"
    )
    path.chmod(0o755)
    return path


def sync_remote(host: Host, image: Path) -> None:
    """Copy the harness, cases and image to the remote workdir.  The image is
    sparse; rsync's delta transfer keeps repeated runs cheap."""
    work = host.workdir
    run(ssh_cmd(host, f"mkdir -p {shlex.quote(work)}/tools {shlex.quote(work)}/tests "
                      f"{shlex.quote(work)}/build"), timeout=30)
    for src, dst in (
        (ROOT / "tools" / "test_qemu.py", f"{work}/tools/"),
        (ROOT / "tests" / "cases.txt", f"{work}/tests/"),
    ):
        p = subprocess.run(
            ["rsync", "-az", "--sparse", str(src), f"{host.ssh}:{dst}"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if p.returncode != 0:
            raise RuntimeError(f"rsync {src} failed: {p.stderr.strip()[-300:]}")
    p = subprocess.run(
        ["rsync", "-az", "--sparse", "--checksum", str(image),
         f"{host.ssh}:{work}/build/"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode != 0:
        # Some filesystems return ENODATA for a sparse hole when rsync uses
        # SEEK_HOLE.  Retry without --sparse: it reads the holes as zeroes and
        # still transfers the same image.
        p = subprocess.run(
            ["rsync", "-az", "--checksum", str(image),
             f"{host.ssh}:{work}/build/"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if p.returncode != 0:
        raise RuntimeError(f"rsync {image} failed: {p.stderr.strip()[-300:]}")


def run_serial(host: Host, target: str, timeout_s: int) -> tuple[int, str]:
    image_rel, mode = SERIAL_TARGETS[target]
    image = ROOT / image_rel
    if not image.exists():
        return 2, f"missing image {image}"
    log_name = f"{target}-{host.name}.log"
    if host.remote:
        sync_remote(host, image)
        work = host.workdir
        remote_log = f"{work}/build/{log_name}"
        wrapper = "/tmp/qemu-ferrum-kvm"
        # scp the wrapper rather than relying on a heredoc through ssh.
        tmpdir = Path(tempfile.mkdtemp(prefix="ferrum-farm-"))
        wrapper_local = qemu_wrapper(host, tmpdir)
        p = subprocess.run(["scp", "-q", str(wrapper_local),
                            f"{host.ssh}:{wrapper}"],
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        if p.returncode != 0:
            raise RuntimeError(f"scp wrapper failed: {p.stderr.strip()[-300:]}")
        run(ssh_cmd(host, f"chmod +x {wrapper}"), timeout=15)
        cmd = (f"cd {work} && python3 tools/test_qemu.py "
               f"--image build/{image_rel.split('/')[-1]} --mode {mode} "
               f"--timeout 300 --qemu {wrapper} --log build/{log_name}")
        p = run(ssh_cmd(host, cmd), timeout=timeout_s)
        out = (p.stdout or "") + (p.stderr or "")
        try:
            log = run(ssh_cmd(host, f"cat {remote_log}"), timeout=30).stdout
        except Exception:
            log = ""
        return p.returncode, out + "\n--- remote log ---\n" + log
    # Local: run the harness directly with the KVM wrapper when available.
    tmpdir = Path(tempfile.mkdtemp(prefix="ferrum-farm-"))
    wrapper = qemu_wrapper(host, tmpdir)
    cmd = [sys.executable, str(ROOT / "tools" / "test_qemu.py"),
           "--image", str(image), "--mode", mode, "--timeout", "300",
           "--qemu", str(wrapper), "--log", str(ROOT / "build" / log_name)]
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                       text=True, timeout=timeout_s, cwd=ROOT)
    log = ""
    try:
        log = (ROOT / "build" / log_name).read_text()
    except OSError:
        pass
    return p.returncode, (p.stdout or "") + "\n--- local log ---\n" + log


def run_target(host: Host, target: str, timeout_s: int) -> tuple[int, str, float]:
    t0 = time.time()
    if target in SERIAL_TARGETS:
        rc, out = run_serial(host, target, timeout_s)
    else:
        if host.remote:
            return 2, f"{target} is not a serial target; remote hosts run only " \
                      f"{', '.join(SERIAL_TARGETS)}", 0.0
        p = subprocess.run(["make", target], cwd=ROOT, stdout=subprocess.PIPE,
                           stderr=subprocess.STDOUT, text=True,
                           timeout=timeout_s)
        rc, out = p.returncode, p.stdout or ""
    return rc, out, time.time() - t0


def print_hosts(hosts: list[Host], targets: list[str], state: dict,
                use_heuristic: bool) -> None:
    print(f"{'host':8} {'cores':>5} {'load':>6} {'avail':>7} {'kvm':>4} "
          f"{'reach':>5}  scores")
    for h in hosts:
        scores = " ".join(f"{t}={score(h, t, state, use_heuristic):.2f}"
                          for t in targets) if targets else ""
        print(f"{h.name:8} {h.cores:5d} {h.load1:6.2f} {h.avail_mb:6d}M "
              f"{'yes' if h.kvm else 'no':>4} {'yes' if h.reachable else 'no':>5}  {scores}")
        if not h.reachable:
            print(f"         unreachable: {h.error}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--target", action="append", default=[],
                    help=f"test target; repeatable ({', '.join(SERIAL_TARGETS)} "
                         f"run remotely, anything else runs locally)")
    ap.add_argument("--host", action="append", default=[],
                    help="restrict to a host name; repeatable")
    ap.add_argument("--jobs", type=int, default=1,
                    help="how many targets to run concurrently (default 1)")
    ap.add_argument("--list", action="store_true", help="probe and print hosts")
    ap.add_argument("--dry-run", action="store_true",
                    help="print the assignment without running")
    ap.add_argument("--no-heuristic", action="store_true",
                    help="ignore recorded average runtimes")
    ap.add_argument("--timeout", type=int, default=3600,
                    help="per-target timeout in seconds")
    args = ap.parse_args()

    hosts = load_hosts()
    if args.host:
        hosts = [h for h in hosts if h.name in args.host]
        if not hosts:
            print(f"test_farm: no such host: {args.host}", file=sys.stderr)
            return 2
    targets = args.target or ["test-bios"]
    state = load_state()
    for h in hosts:
        probe(h)
    use_heuristic = not args.no_heuristic

    if args.list or args.dry_run:
        print_hosts(hosts, targets, state, use_heuristic)
        if args.dry_run:
            assignment = pick_hosts(hosts, targets, args.jobs, state, use_heuristic)
            for target, host in assignment:
                print(f"assign {target:16} -> {host.name if host else 'NONE'}")
        return 0

    assignment = pick_hosts(hosts, targets, args.jobs, state, use_heuristic)
    missing = [t for t, h in assignment if h is None]
    if missing:
        print(f"test_farm: no reachable host can run: {', '.join(missing)}",
              file=sys.stderr)
        return 2

    failures = 0
    # A tiny process pool: the farm's jobs are usually 1-4, so threads are fine.
    import concurrent.futures as cf
    results = []
    with cf.ThreadPoolExecutor(max_workers=max(1, args.jobs)) as pool:
        futs = {}
        for target, host in assignment:
            print(f"farm: {target} -> {host.name} "
                  f"(load {host.load1:.2f}/{host.cores}, "
                  f"{'KVM' if host.kvm else 'TCG'})", flush=True)
            futs[pool.submit(run_target, host, target, args.timeout)] = (target, host)
        for fut in cf.as_completed(futs):
            target, host = futs[fut]
            try:
                rc, out, secs = fut.result()
            except Exception as e:
                rc, out, secs = 2, f"{type(e).__name__}: {e}", 0.0
            status = "PASS" if rc == 0 else f"FAIL({rc})"
            print(f"farm: {target} on {host.name}: {status} in {secs:.1f}s",
                  flush=True)
            tail = "\n".join(out.splitlines()[-12:])
            print(tail)
            rec = state.setdefault(host.name, {}).setdefault(target, {"runs": 0, "avg_s": 0.0})
            rec["runs"] = rec.get("runs", 0) + 1
            n = rec["runs"]
            rec["avg_s"] = (rec.get("avg_s", 0.0) * (n - 1) + secs) / n
            rec["last_rc"] = rc
            rec["last_s"] = round(secs, 1)
            results.append((target, host.name, rc, secs))
            if rc != 0:
                failures += 1
    save_state(state)
    print(f"farm: {len(results) - failures}/{len(results)} passed")
    return 0 if failures == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
