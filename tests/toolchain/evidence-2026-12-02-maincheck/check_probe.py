#!/usr/bin/env python3
import os, re, subprocess, sys, time
ROOT = "/home/ubuntu/ferrum-worktrees/pkg-bulk-maincheck"
sys.path.insert(0, os.path.join(ROOT, "tests", "toolchain"))
import guest_toolchain_test as g
WORK = "/home/ubuntu/toolchain-recover/maincheck-run"
os.makedirs(WORK, exist_ok=True)
SOCK = os.path.join(WORK, "serial.sock")
LOG = os.path.join(WORK, "serial.log")
BOOT = "/home/ubuntu/ferrum-worktrees/pkg-bulk-maincheck/build/maincheck-boot.img"
DATA = "/home/ubuntu/toolchain-recover/installed-data.img"
TIMEOUT = int(sys.argv[1]) if len(sys.argv) > 1 else 3600
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
for p in (SOCK, LOG):
    if os.path.exists(p):
        os.unlink(p)
cmd = [QEMU, "-accel", "tcg,tb-size=256", "-M", "q35", "-cpu", "max",
       "-m", "2048", "-smp", "1", "-display", "none", "-no-reboot",
       "-vga", "std", "-nic", "none",
       "-serial", f"unix:{SOCK},server=on,wait=on,logfile={LOG}",
       "-drive", f"file={BOOT},format=raw,if=ide",
       "-drive", f"file={DATA},format=raw,if=none,id=vd0",
       "-device", "virtio-blk-pci,drive=vd0,disable-legacy=on"]
proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL)
transcript = bytearray()
ok = False


def sample(tag):
    out = {}
    try:
        with open(f"/proc/{proc.pid}/io") as f:
            for line in f:
                k, v = line.split(":", 1)
                if k in ("rchar", "wchar", "syscr", "syscw"):
                    out[k] = int(v.strip())
    except OSError:
        pass
    try:
        with open(f"/proc/{proc.pid}/status") as f:
            for line in f:
                if line.startswith(("VmHWM:", "VmRSS:", "VmPeak:")):
                    k, v = line.split(":", 1)
                    out[k] = v.strip()
    except OSError:
        pass
    print(f"{tag}: {out}", flush=True)


t0 = time.monotonic()
try:
    ser = g.Serial(g.connect_unix(SOCK, 120))
    boot = ser.read_until(g.PROMPT, 1800)
    transcript += boot
    print("boot:", b"boot complete" in boot, flush=True)
    if g.PROMPT not in boot:
        raise RuntimeError("no shell prompt")
    m = b""
    for _ in range(8):
        ser.send("mount")
        m = ser.read_until(g.PROMPT, 300)
        transcript += m
        print(m.decode("utf-8", "replace")[-1000:], flush=True)
        if b"/disk" in m and b"ferrumfs2" in m:
            break
        time.sleep(10)
    if b"/disk" not in m:
        raise RuntimeError("disk not mounted")
    sample("before-check")
    t1 = time.monotonic()
    ser.send("run /bin/pkg check")
    out = ser.read_until(g.PROMPT, TIMEOUT)
    transcript += out
    elapsed = time.monotonic() - t1
    text = out.decode("utf-8", "replace")
    print(text[-4000:], flush=True)
    print(f"check_elapsed_s={elapsed:.1f} qemu_poll={proc.poll()}", flush=True)
    ok = bool(re.search(r"run: pid \d+ exited \(0\)", text)) and "pkg: check OK" in text
    print("PASS" if ok else "FAIL", flush=True)
finally:
    print(f"qemu_at_finally={proc.poll()}", flush=True)
    sample("at-end")
    try:
        proc.terminate()
        proc.wait(15)
    except Exception:
        proc.kill()
    with open(os.path.join(WORK, "transcript.log"), "ab") as fh:
        fh.write(transcript)
    print(f"total_s={time.monotonic()-t0:.1f}", flush=True)
sys.exit(0 if ok else 1)
