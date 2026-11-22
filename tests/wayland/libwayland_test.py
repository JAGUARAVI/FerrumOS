#!/usr/bin/env python3
"""G7 M1: real libwayland-client `wl_shm` surface against the G6 compositor.

This does not use the hand-written wire client.  It builds
`tests/wayland/libwayland_shm_client.c` against the vendored Wayland 1.22
client headers and the generated xdg-shell client protocol, links the host
`libwayland-client.so.0`, injects the client plus its runtime dependencies into
a FerrumFS test image, starts `build/diskbin/wayland`, and verifies the mapped
640x480 surface through QMP screendump pixels.

This is a real libwayland-client proof for the bounded G6 compositor.  It is
not Weston/Sway/GTK/Hyprland/toolkit compatibility.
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
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
LIBVENDOR = os.path.join(ROOT, "tests", "wayland", "libwayland")
CLIENT_SRC = os.path.join(ROOT, "tests", "wayland", "libwayland_shm_client.c")
XDG_SRC = os.path.join(LIBVENDOR, "xdg-shell-protocol.c")
CLIENT_ELF = os.path.join(BUILD, "diskbin", "wlclient-libwayland")
LOG = os.path.join(BUILD, "libwayland-test.log")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def host_libwayland() -> tuple[str, str]:
    """Return (directory, soname) for the host libwayland-client runtime."""
    soname = "libwayland-client.so.0"
    candidates = [
        os.path.join("/lib/x86_64-linux-gnu", soname),
        os.path.join("/usr/lib/x86_64-linux-gnu", soname),
        os.path.join("/lib64", soname),
        os.path.join("/usr/lib64", soname),
    ]
    for path in candidates:
        if os.path.exists(path) or os.path.islink(path):
            return os.path.dirname(path), soname
    out = subprocess.run(["ldconfig", "-p"], capture_output=True, text=True).stdout
    for line in out.splitlines():
        if soname in line and "=>" in line:
            path = line.split("=>", 1)[1].strip()
            if os.path.exists(path):
                return os.path.dirname(path), soname
    fail("host libwayland-client.so.0 missing (install libwayland-client)")


def build_client() -> None:
    libdir, soname = host_libwayland()
    os.makedirs(os.path.dirname(CLIENT_ELF), exist_ok=True)
    cmd = [
        "gcc", "-O2", "-Wall", "-Wextra",
        "-o", CLIENT_ELF, CLIENT_SRC, XDG_SRC,
        "-I", LIBVENDOR,
        "-L", libdir,
        f"-Wl,-l:{soname}",
        f"-Wl,-rpath-link,{libdir}",
    ]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        fail("libwayland client build failed:\n" + r.stderr[-4000:])
    if r.stderr.strip():
        print("  libwayland client warnings:\n" + r.stderr[-1500:])


def runtime_deps(path: str) -> list[tuple[str, str]]:
    """[(host source, guest /lib/name or /lib64/ld...)] from ldd."""
    out = subprocess.run(["ldd", path], capture_output=True, text=True).stdout
    deps: list[tuple[str, str]] = []
    for line in out.splitlines():
        line = line.strip()
        if not line or "not found" in line:
            if "not found" in line:
                fail("unresolved client dependency: " + line)
            continue
        if "=>" in line:
            name, rest = line.split("=>", 1)
            name = name.strip()
            src = rest.strip().split(" (", 1)[0].strip()
            if name == "linux-vdso.so.1" or not src:
                continue
            deps.append((src, "/lib/" + name))
        elif line.startswith("/") and "ld-linux" in line:
            src = line.split(" (", 1)[0].strip()
            deps.append((src, "/lib64/ld-linux-x86-64.so.2"))
    return deps


def make_disk(work: str) -> str:
    for path in (w.FS_BASE, w.COMPOSITOR, CLIENT_ELF, w.KERNEL, w.STAGE1, w.STAGE2):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-libwayland after make")
    fs = os.path.join(work, "ferrumfs.img")
    shutil.copyfile(w.FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(w.COMPOSITOR, "/bin/wayland")
    put(CLIENT_ELF, "/bin/wlclient-libwayland")
    for src, guest in runtime_deps(CLIENT_ELF):
        put(src, guest)
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", w.STAGE1, "--stage2", w.STAGE2,
         "--kernel", w.KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def run(keep: bool = False) -> None:
    build_client()
    work = tempfile.mkdtemp(prefix="ferrum-libwayland-")
    s = None
    transcript: list[bytes] = []
    try:
        disk = make_disk(work)
        s = w.Session(disk, virtio=True, keep=keep)
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 90)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        s.serial.send("linux-spawn /disk/bin/wayland --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 60)
        transcript.append(ready)
        if b"WAYLAND-DRM card0" not in ready or b"WAYLAND-READY" not in ready:
            fail("compositor did not initialise DRM: " + repr(ready[-1200:]))
        m = re.search(rb"mode=(\d+)x(\d+)", ready)
        if not m:
            fail("compositor did not report a mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        print(f"  compositor ready: {out_w}x{out_h}, DRM card0")

        s.serial.send("linux-spawn /disk/bin/wlclient-libwayland")
        out = s.serial.read_until(b"LIBWAYLAND-CLIENT-READY", 60)
        transcript.append(out)
        if b"LIBWAYLAND-CLIENT-READY" not in out:
            more = s.serial.read_until(b"LIBWAYLAND-FAIL", 10)
            transcript.append(more)
            fail("libwayland client did not become ready: " + repr((out + more)[-2000:]))
        if b"LIBWAYLAND-FAIL" in out:
            fail("libwayland client reported failure: " + repr(out[-2000:]))

        if b"WAYLAND-MAP" not in out:
            out += s.serial.read_until(b"WAYLAND-MAP", 20)
        # The marker is followed by the placement fields in the same line.
        out += s.serial.read_until(b"\n", 10)
        transcript.append(out)
        mm = re.search(
            rb"WAYLAND-MAP client=(\d+) surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
            out,
        )
        if not mm:
            fail("no complete WAYLAND-MAP line: " + repr(out[-2500:]))
        x, y, cw, ch = map(int, mm.groups()[1:])
        print(f"  libwayland surface: {x},{y} {cw}x{ch}")
        if (cw, ch) != (640, 480):
            fail(f"libwayland surface is {cw}x{ch}, want 640x480")

        time.sleep(0.5)
        shot = os.path.join(BUILD, "libwayland-client.ppm")
        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        if (sw, sh) != (out_w, out_h):
            fail(f"screendump {sw}x{sh} != compositor mode {out_w}x{out_h}")
        w.check_rgb(px, sw, sh, x + 20, y + 20, (255, 0, 0), "libwayland TL")
        w.check_rgb(px, sw, sh, x + cw - 20, y + 20, (0, 255, 0), "libwayland TR")
        w.check_rgb(px, sw, sh, x + 20, y + ch - 20, (0, 0, 255), "libwayland BL")
        w.check_rgb(px, sw, sh, x + cw - 20, y + ch - 20, (255, 255, 255), "libwayland BR")
        w.check_rgb(px, sw, sh, x + cw // 2, y + ch // 2, (255, 0, 255), "libwayland centre")
        if w.save_png(shot, shot[:-4] + ".png"):
            print(f"  wrote {shot[:-4]}.png")
        print("  PASS real libwayland-client bound wl_compositor/wl_shm/xdg_wm_base")
        print("  PASS xdg configure/ack, memfd shm pool, 640x480 surface mapped")
        print("  PASS QMP scanout pixels: quadrants and magenta centre")
    finally:
        if s is not None:
            s.stop()
        else:
            shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    print("== real libwayland-client wl_shm test (G7 M1, q35/virtio-gpu) ==")
    try:
        run(keep=args.keep)
    except w.Fail as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        return 1
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
