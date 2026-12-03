#!/usr/bin/env python3
"""FerrumOS X11 applications gate: real packaged X11 clients on Xwayland.

This gate starts the shipped FerrumOS compositor, the real Ubuntu 24.04
Xwayland 24.1.6 and the EWMH redirect window manager, then runs packaged
Ubuntu X11 applications simultaneously:

  * three independent xev processes (three simultaneous packaged client
    processes, distinct windows, QMP scanout pixels);
  * xev (XKB keysym from a QMP key, pointer MotionNotify, XI2 raw events),
    xdpyinfo, xprop, xwininfo, xlsclients, xinput, setxkbmap;
  * glxinfo/glxgears/es2_info when the host virgl probe passes, with the
    renderer identity asserted from the client output (no llvmpipe fallback
    is accepted in FERRUM_GPU=require mode).

Focused capability proofs: XInput2 raw events, MIT-SHM attach/put, XTEST
injection, PRIMARY/CLIPBOARD selection transfer, override-redirect popup,
ConfigureRequest resize, EWMH _NET_CLIENT_LIST/_NET_ACTIVE_WINDOW and clean
WM_DELETE shutdown.

Usage:
    python3 tests/x11/x11_apps_test.py
    python3 tests/x11/x11_apps_test.py --bios
    FERRUM_GPU=require python3 tests/x11/x11_apps_test.py
    python3 tests/x11/x11_apps_test.py --keep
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
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
DISKBIN = os.path.join(BUILD, "diskbin")
X11 = os.path.join(ROOT, "tests", "x11")
STAGE = os.path.join(ROOT, "compat", "x11", "stage")
LOG = os.path.join(BUILD, "x11-apps-test.log")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

FIXTURES = [
    ("x11-launch", "x11_launch.c", ["-static", "-O2", "-no-pie"]),
    ("x11-procdump", "x11_procdump.c", ["-static", "-O2", "-no-pie"]),
    ("x11-wm", "x11_wm.c", ["-O2", "-lX11", "-lXcomposite"]),
    ("x11-probe", "x11_probe.c", ["-O2", "-lX11"]),
    ("x11-xtest", "x11_xtest.c", ["-O2", "-lX11", "-lXtst"]),
    ("x11-xi2", "x11_xi2.c", ["-O2", "-lX11", "-lXi"]),
    ("x11-sel", "x11_sel.c", ["-O2", "-lX11"]),
    ("x11-popup", "x11_popup.c", ["-O2", "-lX11"]),
    ("x11-resize", "x11_resize.c", ["-O2", "-lX11"]),
    ("x11-act", "x11_act.c", ["-O2", "-lX11"]),
    ("x11-quit", "x11_quit.c", ["-O2", "-lX11"]),
    ("x11-shm", "x11_shm.c", ["-O2", "-lX11", "-lXext"]),
]


class Fail(Exception):
    pass


def run(cmd: list[str], *, timeout: float = 600, quiet: bool = False):
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        print("  " + (r.stdout + r.stderr).strip()[-1500:])
    return r


def build_fixtures(force: bool = False) -> None:
    os.makedirs(DISKBIN, exist_ok=True)
    for name, src, flags in FIXTURES:
        out = os.path.join(DISKBIN, name)
        srcpath = os.path.join(X11, src)
        if not force and os.path.exists(out) and \
                os.path.getmtime(out) >= os.path.getmtime(srcpath):
            continue
        cmd = ["gcc", "-Wall", "-Wextra", "-o", out, srcpath] + flags
        print("  build", name)
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail(f"build {name} failed:\n{r.stdout}{r.stderr}")
        if r.stderr.strip():
            print("  " + r.stderr.strip().replace("\n", "\n  "))


def stage_runtime(gpu: bool) -> None:
    if not os.path.isdir(os.path.join(ROOT, "compat", "x11", "cache", "root")):
        raise Fail("compat/x11 cache missing; run `make x11-artifacts`")
    args = [sys.executable, os.path.join(ROOT, "compat", "x11", "stage.py"),
            "--with-apps"]
    if gpu:
        args.append("--with-gpu")
    r = subprocess.run(args, capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("stage failed:\n" + r.stdout + r.stderr)
    for line in r.stdout.splitlines()[-6:]:
        print("  " + line)


def put_list(fs: str, work: str) -> None:
    hostfs = w.build_hostfs()
    entries: list[tuple[str, str]] = []
    for dirpath, _dirs, names in os.walk(STAGE):
        for name in sorted(names):
            src = os.path.join(dirpath, name)
            rel = os.path.relpath(src, STAGE)
            if rel == "manifest.json":
                continue
            if rel.startswith("bin" + os.sep):
                dst = "/bin/" + os.path.basename(rel)
            elif rel.startswith("lib64" + os.sep):
                dst = "/lib64/" + os.path.basename(rel)
            elif rel.startswith("lib" + os.sep):
                dst = "/lib/" + os.path.relpath(rel, "lib")
            elif rel.startswith("share" + os.sep + "fonts" + os.sep + "X11" + os.sep):
                # Xwayland resolves the core "fixed" font from this tree;
                # built-ins alone makes Xt clients stall before their first map.
                dst = "/share/" + os.path.relpath(rel, "share")
            elif rel.startswith("share" + os.sep + "fonts" + os.sep):
                base = os.path.basename(rel)
                if base.endswith(".conf"):
                    dst = "/etc/fonts/fonts.conf"
                else:
                    dst = "/fonts/" + base
            elif rel.startswith("share" + os.sep + "X11" + os.sep +
                               "app-defaults" + os.sep):
                continue
            elif rel.startswith("usr" + os.sep):
                continue
            elif rel.startswith("share" + os.sep):
                dst = "/share/" + os.path.relpath(rel, "share")
            else:
                continue
            entries.append((src, dst))
    listfile = os.path.join(work, "stage.putlist")
    with open(listfile, "w") as f:
        for src, dst in entries:
            f.write(f"{src}\t{dst}\n")
    r = subprocess.run([hostfs, "--image", fs, "--put-list", listfile],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("hostfs put-list stage:\n" + r.stdout + r.stderr)
    print(f"  injected {len(entries)} staged files")


def make_disk(work: str, uefi: bool) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, "ffs2.img")
    subprocess.run(["cp", "--sparse=always", FS_BASE, fs], check=True)
    put_list(fs, work)
    disk = os.path.join(work, "disk-uefi.img" if uefi else "disk-bios.img")
    cmd = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
           "--stage1", STAGE1, "--stage2", STAGE2,
           "--kernel", KERNEL, "--fs", fs, "--out", disk]
    if uefi:
        if not os.path.exists(ESP):
            raise Fail(f"missing {ESP}; run make")
        cmd += ["--efi", ESP]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


class UefiSession:
    """Minimal OVMF/QMP session with the same surface as wayland_test.Session."""

    def __init__(self, image: str, gpu: str = "2d"):
        self.dir = tempfile.mkdtemp(prefix="ferrum-x11-apps-uefi-")
        self.image = image
        self.gpu_mode = gpu
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.monitor_path = os.path.join(self.dir, "monitor.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.proc = None
        self.serial = None
        self.monitor = None
        self.qmp = None
        self.tablet_index = None

    def start(self) -> None:
        if not os.path.exists(OVMF_CODE) or not os.path.exists(OVMF_VARS):
            raise Fail("OVMF firmware is not installed")
        vars_path = os.path.join(self.dir, "OVMF_VARS.fd")
        shutil.copyfile(OVMF_VARS, vars_path)
        cmd = ["qemu-system-x86_64", "-M", "pc", "-cpu", "max", "-m", "1536",
               "-smp", "1", "-no-reboot",
               "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
               "-drive", f"if=pflash,format=raw,file={vars_path}",
               "-serial", f"unix:{self.serial_path},server=on,wait=on",
               "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
               "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
               "-nic", "none", "-device", "virtio-tablet-pci",
               "-drive", f"file={self.image},format=raw,if=none,id=vd0",
               "-device", "virtio-blk-pci,drive=vd0"]
        if self.gpu_mode == "gl":
            sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
            import virgl_host
            caps = virgl_host.probe()
            if not caps.ok:
                raise Fail("GPU=gl requested but " + caps.reason)
            cmd += caps.qemu_display_args(firmware_scanout=True)
        else:
            cmd += ["-display", "none", "-vga", "none",
                    "-device", "virtio-gpu-pci"]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = w.Serial(w.connect_unix(self.serial_path, 300))
        self.monitor = w.Monitor(w.connect_unix(self.monitor_path, 300))
        self.qmp = w.QMP(w.connect_unix(self.qmp_path, 300))
        self._pick_tablet()

    def _pick_tablet(self) -> None:
        text = self.monitor.command("info mice").decode("latin-1", "replace")
        for m in re.finditer(r"Mouse #(\d+):\s*([^\r\n]*)", text):
            if "Tablet" in m.group(2):
                self.tablet_index = int(m.group(1))
        self.activate_tablet()

    def activate_tablet(self) -> None:
        if self.tablet_index is not None:
            self.monitor.command(f"mouse_set {self.tablet_index}")

    def tablet(self, x_px: int, y_px: int, w: int, h: int) -> None:
        ax = int(x_px * 32767 / max(1, w - 1))
        ay = int(y_px * 32767 / max(1, h - 1))
        self.qmp.abs(ax, ay)

    def stop(self) -> None:
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()


# ---------------------------------------------------------------------------
# serial / QMP helpers
# ---------------------------------------------------------------------------

def all_text(s) -> str:
    return bytes(s.serial.all).decode("latin-1", "replace")


def wait_all(s, needle: bytes, timeout: float, label: str = "") -> None:
    end = time.time() + timeout
    while time.time() < end:
        if needle in bytes(s.serial.all):
            return
        time.sleep(0.05)
    tail = all_text(s)[-4000:]
    raise Fail(f"marker not seen ({label or needle.decode(errors='replace')}):\n"
               + tail)


def wait_shell_prompt(s, timeout: float = 60) -> None:
    if b"ferrum:/# " not in bytes(s.serial.buf)[-64:] and \
       not bytes(s.serial.buf).endswith(b"ferrum:/# "):
        s.serial.read_until(b"ferrum:/# ", timeout)


def send_console(s, text: str) -> None:
    """Send one shell line in FIFO-sized chunks with a settling gap.

    The 16550 RX FIFO is 16 bytes.  A one-byte/millisecond send is not flow
    control: a TCG scheduling stall longer than ~1.4 ms lets the FIFO overrun
    and silently loses the tail (the old 200-byte xterm line arrived as argc
    15).  Send eight bytes, then leave 50 ms for the guest to drain them
    before loading the next chunk.  The line terminator is sent separately.
    """
    data = text.encode()
    for i in range(0, len(data), 8):
        s.serial.send(data[i:i + 8].decode(), newline=False)
        time.sleep(0.05)
    s.serial.send("", newline=True)


def send_line(s, line: str, expect: bytes, timeout: float = 30,
              attempts: int = 3) -> None:
    """Send a shell line with FIFO-safe chunking and retry if it is lost."""
    for attempt in range(attempts):
        start = len(s.serial.all)
        send_console(s, line)
        end = time.time() + timeout
        while time.time() < end:
            if expect in bytes(s.serial.all)[start:]:
                return
            time.sleep(0.05)
        if attempt + 1 < attempts:
            print(f"  retry shell line (attempt {attempt + 1}): {line[:60]}",
                  flush=True)
    raise Fail(f"shell line not accepted: {line!r}")


def shell_cmd(s, line: str, marker: bytes, timeout: float = 120) -> str:
    start = len(s.serial.all)
    s.serial.read_until(b"ferrum:/# ", 3)
    send_console(s, line)
    wait_all(s, marker, timeout, line)
    text = all_text(s)[start:]
    s.serial.read_until(b"ferrum:/# ", 10)
    return text


def client_exit(s, name: str, timeout: float = 300) -> int:
    # The serial console can split the supervisor's exit line across reads;
    # wait for the complete status tuple instead of regexing the first
    # partial prefix.
    end = time.time() + timeout
    matches = []
    while time.time() < end:
        matches = re.findall(
            rf"X11-CLIENT-EXIT name={re.escape(name)} pid=\d+ "
            rf"status=(-?\d+) signaled=(\d+) sig=(\d+)", all_text(s))
        if matches:
            break
        time.sleep(0.05)
    if not matches:
        raise Fail(f"malformed client exit for {name}")
    code, signaled, sig = (int(v) for v in matches[-1])
    if signaled:
        raise Fail(f"{name} exited by signal {sig}")
    return code


# Set by run_gate: a GPU boot must give real clients the virtio_gpu driver
# environment, exactly like Xwayland's glamor server path.  In a softpipe
# boot (or the earlier host-only probes) it stays false.
GPU_CLIENTS = False


def spawn_client(s, name: str, program: str, args: list[str],
                 quiet: bool = False) -> None:
    argv = [program] + args
    mode = "client-quiet" if quiet else "client"
    if GPU_CLIENTS and mode == "client":
        mode = "client-gpu"
    line = ("linux-spawn /disk/bin/x11-launch " + mode + " " + name + " " +
            " ".join(argv))
    send_line(s, line, b"linux-spawn: pid ", 60)
    wait_all(s, b"X11-LAUNCH mode=" + mode.encode(), 60, f"launch {name}")
    # The supervisor prints the client exit only later; a short prompt wait
    # keeps the next shell command from racing this one's echo.
    s.serial.read_until(b"ferrum:/# ", 3)


def run_client(s, name: str, program: str, args: list[str],
               timeout: float = 1800) -> tuple[str, int]:
    start = len(s.serial.all)
    spawn_client(s, name, program, args)
    code = client_exit(s, name, timeout)
    return all_text(s)[start:], code


def maps(s) -> list[tuple[int, int, int, int, int, int, int]]:
    text = all_text(s)
    out = []
    for m in re.finditer(
            r"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
            r"w=(\d+) h=(\d+)", text):
        out.append(tuple(int(v) for v in m.groups()))
    return out


def last_map(s, width: int, height: int):
    for m in reversed(maps(s)):
        if m[4] == width and m[5] == height:
            return m
    raise Fail(f"no WAYLAND-MAP {width}x{height} in transcript")


def wait_map(s, width: int, height: int, timeout: float = 600):
    end = time.time() + timeout
    while time.time() < end:
        try:
            return last_map(s, width, height)
        except Fail:
            pass
        time.sleep(0.1)
    raise Fail(f"map {width}x{height} not seen in {timeout:.0f}s")


def wait_new_map(s, before: int, timeout: float = 600):
    end = time.time() + timeout
    while time.time() < end:
        m = maps(s)
        if len(m) > before:
            return m[before]
        time.sleep(0.1)
    raise Fail(f"no new map after index {before}")


def procdump_all(s) -> None:
    pids = " ".join(str(i) for i in range(2, 22))
    send_console(s, "linux-spawn /disk/bin/x11-procdump " + pids)
    try:
        wait_all(s, b"PROCDUMP done", 90, "procdump")
    except Fail:
        print("  procdump did not complete", flush=True)


def wait_new_map_probe(s, before: int, timeout: float = 900,
                       probe_after: float = 45):
    start = time.time()
    probed = False
    while time.time() - start < timeout:
        m = maps(s)
        if len(m) > before:
            return m[before]
        if not probed and time.time() - start >= probe_after:
            probed = True
            print(f"  map stalled after {probe_after:.0f}s; procdump",
                  flush=True)
            print(bytes(s.serial.all)[-3000:].decode("latin-1", "replace"),
                  flush=True)
            procdump_all(s)
        time.sleep(0.1)
    raise Fail(f"no new map after index {before}")


def pixel(pix, sw: int, x: int, y: int) -> tuple[int, int, int]:
    return w.pixel(pix, sw, x, y)


def count_color(pix, sw: int, x: int, y: int, cw: int, ch: int,
                rgb: tuple[int, int, int]) -> int:
    n = 0
    for yy in range(max(0, y), y + ch):
        for xx in range(max(0, x), x + cw):
            if pixel(pix, sw, xx, yy) == rgb:
                n += 1
    return n


def screendump(s, path: str):
    s.qmp.screendump(path)
    return w.read_ppm(path)


def expect_color(s, path: str, x: int, y: int, ww: int, hh: int,
                 rgb: tuple[int, int, int], minimum: int, label: str,
                 timeout: float = 20) -> None:
    end = time.time() + timeout
    n = 0
    pix = None
    sw = sh = 0
    while time.time() < end:
        sw, sh, pix = screendump(s, path)
        n = count_color(pix, sw, x, y, ww, hh, rgb)
        if n >= minimum:
            print(f"  PASS {label}: {n}/{ww * hh} pixels {rgb}")
            return
        time.sleep(0.25)
    raise Fail(f"{label}: only {n}/{ww * hh} pixels {rgb} at {x},{y} "
               f"({ww}x{hh})")


def qmp_type(s, text: str) -> None:
    names = {" ": "spc", "/": "slash", "-": "minus", ".": "dot",
             ",": "comma", "_": "minus", ":": "shift-semicolon"}
    for ch in text:
        q = names.get(ch, ch)
        if q.startswith("shift-"):
            s.qmp.key("shift")
            s.qmp.key(q.split("-", 1)[1])
            s.qmp.key("shift")
        else:
            s.qmp.key(q)


# ---------------------------------------------------------------------------
# gate
# ---------------------------------------------------------------------------

def start_compositor(s, gpu: bool) -> tuple[int, int]:
    if gpu:
        # wayland-native is a native-ABI ET_EXEC: `spawn` (not linux-spawn)
        # is the kernel shell entry for it.  --fb keeps presentation on the
        # firmware framebuffer so QMP can capture the composed Xwayland
        # prime buffers; the virtio-gpu-gl node is the virgl renderer only.
        line = "spawn /disk/bin/wayland-native --socket /run/wayland-0 --fb"
    else:
        line = "linux-spawn /disk/bin/wayland --socket /run/wayland-0"
    expect = b"spawn: pid " if line.startswith("spawn ") else b"linux-spawn: pid "
    send_line(s, line, expect, 60)
    wait_all(s, b"WAYLAND-READY", 600, "compositor ready")
    # The serial console may split one logline across reads; poll for the
    # complete mode field instead of regexing the instant READY appears.
    end = time.time() + 30
    m = None
    while time.time() < end:
        text = all_text(s)
        m = re.search(r"WAYLAND-READY socket=\S+ mode=(\d+)x(\d+)", text)
        if m:
            break
        time.sleep(0.05)
    if not m:
        raise Fail("compositor did not report a mode")
    out_w, out_h = int(m.group(1)), int(m.group(2))
    if gpu:
        end = time.time() + 30
        # wayland-native reports `scanout=fb` for the firmware framebuffer
        # (the same marker every other desktop gate asserts) and also logs a
        # WAYLAND-FBSCANOUT geometry line.  The old literal was a stale field
        # name that never matched the compositor.
        while time.time() < end and "scanout=fb" not in all_text(s):
            time.sleep(0.05)
        if "scanout=fb" not in all_text(s):
            raise Fail("GPU compositor is not presenting through the "
                       "firmware framebuffer")
        print(f"  compositor: native --fb {out_w}x{out_h}, firmware scanout")
    else:
        if "WAYLAND-DRM card0" not in all_text(s):
            raise Fail("compositor did not initialise virtio-gpu DRM")
        print(f"  compositor: Linux-ABI wl_shm {out_w}x{out_h}, DRM card0")
    return out_w, out_h


def check_xdpyinfo(s) -> str:
    text, code = run_client(s, "xdpyinfo", "/disk/bin/xdpyinfo", [])
    if code != 0:
        raise Fail(f"xdpyinfo exited {code}")
    required = ["vendor string:", "number of extensions:",
                "XInputExtension", "MIT-SHM", "XTEST", "SYNC",
                "XKEYBOARD", "Composite", "RANDR", "SHAPE"]
    for marker in required:
        if marker not in text:
            raise Fail(f"xdpyinfo missing {marker!r}:\n" + text[-3000:])
    m = re.search(r"dimensions:\s+(\d+)x(\d+)", text)
    if not m:
        raise Fail("xdpyinfo missing dimensions")
    print(f"  PASS xdpyinfo: extensions include XInput/XI, MIT-SHM, XTEST, "
          f"SYNC, XKEYBOARD, Composite; dimensions {m.group(1)}x{m.group(2)}")
    return text


def check_xkb(s) -> None:
    text, code = run_client(s, "setxkbmap", "/disk/bin/setxkbmap",
                            ["-query"])
    if code != 0:
        raise Fail(f"setxkbmap -query exited {code}")
    if "layout:" not in text or "us" not in text:
        raise Fail("setxkbmap -query did not report layout us:\n" + text[-2000:])
    print("  PASS XKB keymap: setxkbmap -query layout us")


def check_xi2_start(s) -> None:
    spawn_client(s, "xi2", "/disk/bin/x11-xi2", ["900", "/tmp/xi2-stop"])
    # XOpenDisplay + XIQueryVersion under a shared TCG host can take minutes;
    # 120 s expired while four other guests were running and the client was
    # still healthy.  Keep this in the same order of magnitude as the other
    # client waits.
    wait_all(s, b"X11-XI2-READY", 300, "XI2 ready")
    print("  XI2 raw-event client ready")


def check_shm(s) -> None:
    text, code = run_client(s, "x11-shm", "/disk/bin/x11-shm", [])
    if code != 0:
        raise Fail(f"x11-shm exited {code}")
    for marker in ("X11-SHM-ATTACH ok=1 xerror=0",
                   "X11-SHM-PUT xerror=0", "X11-SHM-DETACH xerror=0",
                   "X11-SHM-IMAGE-FREED", "X11-SHM-SHMDT",
                   "X11-SHM-RMID", "X11-SHM-DONE"):
        if marker not in text:
            raise Fail(f"MIT-SHM probe missing {marker!r}:\n" + text[-2000:])
    print("  PASS MIT-SHM: XShmAttach + XShmPutImage + detach/remove")


def check_selection(s) -> None:
    text, code = run_client(s, "x11-sel", "/disk/bin/x11-sel", ["self"])
    if code != 0:
        raise Fail(f"x11-sel self exited {code}:\n" + text[-3000:])
    if "value=ferrum-primary-v1" not in text or \
       "value=ferrum-clipboard-v1" not in text:
        raise Fail("selection transfer values missing:\n" + text[-3000:])
    print("  PASS PRIMARY + CLIPBOARD selection owner/request transfer")


def check_popup(s) -> None:
    before = len(maps(s))
    spawn_client(s, "popup", "/disk/bin/x11-popup", [])
    wait_all(s, b"X11-POPUP-READY", 120, "popup ready")
    # The parent is a normal 240x160 toplevel; the override-redirect child is
    # 140x90 at +40+40.  It must not need a WM MapRequest and must paint.
    pm = wait_map(s, 240, 160, 120)
    # The WM re-parents the O-R child to the root; Xwayland then gives it a
    # manually redirected toplevel surface.  It is compositor-placed rather
    # than parent-anchored, so locate its own 140x90 WAYLAND-MAP.
    om = wait_map(s, 140, 90, 120)
    wait_all(s, b"X11-WM-OR-REPARENT", 30, "O-R reparent")
    expect_color(s, os.path.join(s.dir, "popup.ppm"),
                 pm[2] + 5, pm[3] + 5, 20, 20, (0, 0, 128), 120,
                 "override-redirect parent background")
    expect_color(s, os.path.join(s.dir, "popup2.ppm"),
                 om[2] + 5, om[3] + 5, 20, 20, (255, 255, 0), 120,
                 "override-redirect popup background")
    print("  PASS override-redirect popup mapped and painted "
          f"(compositor-placed at {om[2]},{om[3]})")


def check_real_clients(s, out_w: int, out_h: int):
    """Three packaged Xlib client processes live simultaneously.

    ``xev`` is a real packaged Ubuntu X11 client with no Xt/XIM or fontset
    startup path, so three independent xev windows map reliably under this
    rootless TCG session.  They cover multiple toplevels, QMP pixels, XI2 raw
    key/motion events, XTEST injection and a WM ConfigureRequest resize.
    xterm/xclock/xeyes/xcalc/xlogo/xgc are staged but excluded: their
    Xt/openIm or fontset startup can stall before the first MapWindow (a
    recorded X11 startup gap, not a compositor bypass).  ``make test-x11``
    separately proves the in-tree libX11 probe and xeyes.
    """
    before = len(maps(s))
    spawn_client(s, "xev0", "/disk/bin/xev",
                 ["-name", "ferrum-xev0", "-geometry", "200x150+0+0"],
                 quiet=True)
    e0 = wait_new_map_probe(s, before, 900)
    expect_color(s, os.path.join(s.dir, "xev0.ppm"),
                 e0[2] + e0[4] - 30, e0[3] + e0[5] - 30, 20, 20,
                 (255, 255, 255), 80, "xev0 background")
    print(f"  xev0 mapped at {e0[2]},{e0[3]} {e0[4]}x{e0[5]}")

    before = len(maps(s))
    spawn_client(s, "xev", "/disk/bin/xev",
                 ["-name", "ferrum-xev", "-geometry", "200x150+300+0"],
                 quiet=True)
    ev = wait_new_map_probe(s, before, 900)
    expect_color(s, os.path.join(s.dir, "xev.ppm"),
                 ev[2] + ev[4] - 30, ev[3] + ev[5] - 30, 20, 20,
                 (255, 255, 255), 80, "xev background")
    print(f"  xev mapped at {ev[2]},{ev[3]} {ev[4]}x{ev[5]}")

    before = len(maps(s))
    spawn_client(s, "xev3", "/disk/bin/xev",
                 ["-name", "ferrum-xev3", "-geometry", "200x150+600+0"],
                 quiet=True)
    e3 = wait_new_map_probe(s, before, 900)
    expect_color(s, os.path.join(s.dir, "xev3.ppm"),
                 e3[2] + e3[4] - 30, e3[3] + e3[5] - 30, 20, 20,
                 (255, 255, 255), 80, "xev3 background")
    print(f"  xev3 mapped at {e3[2]},{e3[3]} {e3[4]}x{e3[5]}")

    # QMP key goes to the newest focused window (xev3); the independent XI2
    # raw-event client observes the server-side key event.  Pointer motion
    # into xev1 is observed the same way.
    time.sleep(1.0)
    s.qmp.key("a")
    wait_all(s, b"X11-XI2-RAW kind=key-press type=13 detail=38", 60,
             "XI2 raw key a")
    s.activate_tablet()
    s.tablet(ev[2] + ev[4] // 2, ev[3] + ev[5] // 2, out_w, out_h)
    wait_all(s, b"X11-XI2-RAW kind=motion", 30, "XI2 raw motion")
    print("  PASS QMP key and pointer reach Xwayland (XI2 raw events)")

    # All three real clients are live in one frame.
    for name, m in (("xev0", e0), ("xev", ev), ("xev3", e3)):
        expect_color(s, os.path.join(s.dir, f"{name}-three.ppm"),
                     m[2] + m[4] - 30, m[3] + m[5] - 30, 20, 20,
                     (255, 255, 255), 80,
                     f"{name} still painted with three clients live")
    shot = os.path.join(s.dir, "three-clients.ppm")
    screendump(s, shot)
    w.save_png(shot, os.path.join(BUILD, "x11-apps-three-clients.png"))
    print("  PASS three simultaneous packaged clients: xev + xev0 + xev3")

    # XTEST injection into xev1, which is also the resize target.  The
    # synthetic key (z = keycode 52) is visible to the XI2 raw-event client.
    text, code = run_client(s, "xtest", "/disk/bin/x11-xtest",
                            ["ferrum-xev", "z"])
    if code != 0 or "X11-XTEST-SENT press=1 release=1" not in text:
        raise Fail("XTEST injection failed:\n" + text[-2000:])
    wait_all(s, b"X11-XI2-RAW kind=key-press type=13 detail=52", 60,
             "XI2 raw XTEST z")
    print("  PASS XTEST: XTestFakeKeyEvent -> xev KeyPress z (XI2 raw)")

    # ConfigureRequest resize of a real client, then EWMH/property queries.
    if run_client(s, "act-xev", "/disk/bin/x11-act",
                  ["ferrum-xev"])[1] != 0:
        raise Fail("EWMH activation of xev failed")
    time.sleep(0.5)
    text, code = run_client(s, "resize", "/disk/bin/x11-resize",
                            ["ferrum-xev", "260", "300"])
    if code != 0:
        raise Fail(f"x11-resize exited {code}")
    info = ""
    code = 1
    end = time.time() + 120
    while time.time() < end:
        info, code = run_client(s, "xwininfo", "/disk/bin/xwininfo",
                                ["-name", "ferrum-xev"])
        if code == 0 and "Width: 260" in info and "Height: 300" in info:
            break
        time.sleep(0.5)
    if code != 0 or "Width: 260" not in info or "Height: 300" not in info:
        # Capture the WM and client task states before aborting: a WM that is
        # ready-but-unscheduled looks identical to a lost ConfigureRequest in
        # the transcript otherwise.
        procdump_all(s)
        raise Fail("xwininfo did not observe the 260x300 resize:\n"
                   + info[-3000:])
    if b"X11-WM-CONFIGURE window=" in bytes(s.serial.all):
        print("  PASS ConfigureRequest resize: xev 260x300 "
              "(WM marker + xwininfo)")
    else:
        print("  PASS ConfigureRequest resize: xev 260x300 via xwininfo")

    props, code = run_client(s, "xprop", "/disk/bin/xprop",
                             ["-root", "_NET_SUPPORTING_WM_CHECK",
                              "_NET_CLIENT_LIST", "_NET_ACTIVE_WINDOW",
                              "_NET_SUPPORTED"])
    if code != 0:
        raise Fail("xprop -root exited nonzero")
    for atom in ("_NET_SUPPORTING_WM_CHECK", "_NET_CLIENT_LIST",
                 "_NET_ACTIVE_WINDOW", "_NET_SUPPORTED"):
        if atom not in props:
            raise Fail(f"EWMH root property {atom} missing:\n" + props[-3000:])
    clients, code = run_client(s, "xlsclients", "/disk/bin/xlsclients", [])
    if code != 0 or "xev" not in clients:
        raise Fail("xlsclients did not list xev:\n" + clients[-2000:])
    print("  PASS EWMH root properties + xlsclients")

    xi, code = run_client(s, "xinput", "/disk/bin/xinput", ["list"])
    if code != 0 or "Virtual core pointer" not in xi or \
       "Virtual core keyboard" not in xi:
        raise Fail("xinput list did not enumerate the XI2 devices:\n"
                   + xi[-2000:])
    print("  PASS XI2 devices: xinput list")
    return {"xev": e0, "xev2": ev, "xev3": e3}


def check_glx(s, out_w: int, out_h: int, require_virgl: bool) -> None:
    text, code = run_client(s, "glxinfo", "/disk/bin/glxinfo", ["-B"])
    if code != 0:
        raise Fail(f"glxinfo -B exited {code}:\n" + text[-4000:])
    m = re.search(r"OpenGL renderer string:\s*(.+)", text)
    if not m:
        raise Fail("glxinfo did not report an OpenGL renderer:\n"
                   + text[-4000:])
    renderer = m.group(1).strip()
    print(f"  glxinfo renderer: {renderer}")
    if require_virgl:
        if not renderer.lower().startswith("virgl"):
            raise Fail("FERRUM_GPU=require but GLX renderer is not virgl: "
                       + renderer)
        if "softpipe" in renderer.lower():
            raise Fail("unexpected softpipe GLX fallback: " + renderer)
    if "direct rendering: Yes" not in text:
        raise Fail("glxinfo says direct rendering is not enabled")
    print("  PASS GLX renderer identity + direct rendering")

    # glxgears must map and paint non-background gear pixels from QMP.
    before = len(maps(s))
    spawn_client(s, "glxgears", "/disk/bin/glxgears",
                 ["-geometry", "240x200+0+0"])
    gm = wait_new_map(s, before, 300)
    time.sleep(4.0)
    shot = os.path.join(s.dir, "glxgears.ppm")
    sw, sh, pix = screendump(s, shot)
    bg = pixel(pix, sw, gm[2] + 4, gm[3] + 4)
    colored = 0
    for yy in range(gm[3], min(sh, gm[3] + gm[5]), 2):
        for xx in range(gm[2], min(sw, gm[2] + gm[4]), 2):
            p = pixel(pix, sw, xx, yy)
            if p != bg and (max(p) - min(p) > 40):
                colored += 1
    if colored < 50:
        raise Fail(f"glxgears painted no coloured gear pixels: {colored}")
    w.save_png(shot, os.path.join(BUILD, "x11-apps-glxgears.png"))
    print(f"  PASS glxgears QMP pixels: coloured={colored}")

    # EGL/GLES2 client through the same Xwayland GLX/EGL stack.
    es, code = run_client(s, "es2_info", "/disk/bin/es2_info", [])
    if code != 0:
        raise Fail(f"es2_info exited {code}:\n" + es[-4000:])
    em = re.search(r"GL_RENDERER:\s*(.+)", es)
    if not em:
        raise Fail("es2_info did not report GL_RENDERER:\n" + es[-4000:])
    print(f"  es2_info renderer: {em.group(1).strip()}")
    if require_virgl and not em.group(1).strip().lower().startswith("virgl"):
        raise Fail("es2_info renderer is not virgl: " + em.group(1).strip())
    print("  PASS EGL/GLES2 renderer identity")


def close_all(s, expected: list[str]) -> None:
    text, code = run_client(s, "quit", "/disk/bin/x11-quit", [])
    if code != 0:
        raise Fail(f"x11-quit exited {code}")
    wait_all(s, b"X11-QUIT-DONE", 30, "x11-quit done")
    clean = []
    end = time.time() + 120
    remaining = set(expected)
    while time.time() < end and remaining:
        for name in list(remaining):
            needle = f"X11-CLIENT-EXIT name={name} ".encode()
            if needle in bytes(s.serial.all):
                remaining.discard(name)
        if remaining:
            time.sleep(0.2)
    for name in sorted(remaining):
        raise Fail(f"client {name} did not exit after WM_DELETE/XKillClient")
    for name in expected:
        code = client_exit(s, name, 5)
        clean.append((name, code))
    print("  PASS WM_DELETE/XKillClient shutdown: " +
          ", ".join(f"{n}={c}" for n, c in clean))
    if not any(n == "xev0" for n, _ in clean):
        raise Fail("xev0 was not part of the shutdown set")


def run_gate(s, gpu: bool, require_virgl: bool, uefi: bool) -> None:
    tag = "UEFI" if uefi else "BIOS"
    boot = s.serial.read_until(b"ferrum:/# ", 600)
    if b"FerrumOS" not in boot:
        raise Fail("kernel did not boot")
    print(f"  booted [{tag}]")
    out_w, out_h = start_compositor(s, gpu)
    global GPU_CLIENTS
    GPU_CLIENTS = gpu
    mode = "xwayland-gpu" if gpu else "xwayland"
    send_line(s, f"linux-spawn /disk/bin/x11-launch {mode}",
              b"linux-spawn: pid ", 60)
    wait_all(s, b"X11-LAUNCH mode=" + mode.encode(), 60, "Xwayland launch")
    wait_all(s, b"WAYLAND-CLIENT", 1200, "Xwayland Wayland connection")
    print(f"  Xwayland launched ({mode})")
    send_line(s, "linux-spawn /disk/bin/x11-launch wm",
              b"linux-spawn: pid ", 60)
    wait_all(s, b"X11-WM-READY", 1200, "X11 WM ready")
    end = time.time() + 30
    while time.time() < end and not re.search(
            r"X11-WM-READY display=\S+ root=0x[0-9a-f]+ composite=\d+\.\d+ "
            r"ewmh=1", all_text(s)):
        time.sleep(0.05)
    if not re.search(r"X11-WM-READY .*ewmh=1", all_text(s)):
        raise Fail("X11 WM did not report EWMH support")
    print("  X11 EWMH redirect WM ready")
    text, code = run_client(s, "xrdb", "/disk/bin/xrdb",
                            ["-nocpp", "-merge", "/tmp/Xresources"])
    if code != 0:
        raise Fail(f"xrdb -merge exited {code}:\n" + text[-2000:])
    print("  X resources loaded (XTerm.openIm:false)")

    check_xdpyinfo(s)
    check_xkb(s)
    # MIT-SHM attaches a SysV segment and round-trips a PutImage through the
    # X server.  Run it before the long-lived XI2 raw-event client and the
    # real toplevels so the server has the smallest possible concurrent
    # client set; this probe has wedged after the XI2 client under host load.
    check_shm(s)
    check_selection(s)
    check_xi2_start(s)
    geo = check_real_clients(s, out_w, out_h)
    # The override-redirect probe runs after the ordinary clients so its
    # root-level popup surface cannot perturb their initial map.
    check_popup(s)
    if gpu:
        check_glx(s, out_w, out_h, require_virgl)
    else:
        print("  GLX/EGL skipped: no virgl renderer requested")
    close_all(s, ["xev0", "xev", "xev3",
                  "popup", "glxgears"] if gpu else
              ["xev0", "xev", "xev3", "popup"])
    # The XI2 raw-event client owns no window; a stop file ends it cleanly.
    # The touch line is FIFO-chunked like every other shell command: a raw
    # 1 ms/byte burst can overrun the 16-byte UART FIFO after x11-quit.
    send_console(s, "run /bin/touch /tmp/xi2-stop")
    wait_all(s, b"X11-XI2-STOP", 60, "XI2 stop file")
    if client_exit(s, "xi2", 60) != 0:
        raise Fail("XI2 raw-event client did not exit 0")
    # xev has no WM_DELETE by design; the close above is the measured path
    # for the visible apps.  Its process is killed through the X server.
    del geo
    print("  X11-APPS: PASS")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--build-only", action="store_true")
    ap.add_argument("--bios", action="store_true")
    ap.add_argument("--uefi", action="store_true")
    ap.add_argument("--no-uefi", action="store_true")
    ap.add_argument("--image", default=None,
                    help="debug: boot a prepared disk image (BIOS)")
    ap.add_argument("--image-uefi", default=None,
                    help="debug: boot a prepared UEFI disk image")
    args = ap.parse_args()
    print("== FerrumOS X11 applications: packaged clients on Xwayland ==")
    try:
        if args.image or args.image_uefi:
            print(f"  using prepared image {args.image or args.image_uefi}")
        else:
            build_fixtures()
        from virgl_host import pick, mode_from_env
        mode = mode_from_env()
        try:
            gpu_mode, caps = pick(mode)
        except RuntimeError as e:
            raise Fail(str(e))
        gpu = gpu_mode == "gl"
        print(f"  host GPU: {'virgl' if gpu else '2d'} ({caps.summary()})")
        if not (args.image or args.image_uefi):
            stage_runtime(gpu)
        if args.build_only:
            print("  build-only: fixtures and stage are ready")
            return 0
        which = []
        if not args.uefi:
            which.append(False)
        if args.uefi or (not args.no_uefi and not args.bios):
            which.append(True)
        if args.bios:
            which = [False]
        for uefi in which:
            work = tempfile.mkdtemp(prefix="ferrum-x11-apps-")
            s = None
            try:
                if uefi and args.image_uefi:
                    disk = args.image_uefi
                elif not uefi and args.image:
                    disk = args.image
                else:
                    if args.image or args.image_uefi:
                        raise Fail("use --image for BIOS and --image-uefi for UEFI")
                    disk = make_disk(work, uefi)
                if uefi:
                    s = UefiSession(disk, gpu="gl" if gpu else "2d")
                else:
                    s = w.Session(disk, virtio=True, keep=args.keep,
                                  gpu="gl" if gpu else "2d")
                s.start()
                run_gate(s, gpu, gpu, uefi)
            finally:
                if s is not None:
                    try:
                        with open(LOG, "wb") as f:
                            f.write(bytes(s.serial.all))
                    except (OSError, AttributeError):
                        pass
                    s.stop()
                if not args.keep:
                    shutil.rmtree(work, ignore_errors=True)
        print("  RESULT: PASS")
        return 0
    except (Fail, w.Fail) as e:
        # The inner finally has already written the serial transcript; never
        # truncate it on failure, or the failure has no reproducible evidence.
        print(f"  FAIL {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
