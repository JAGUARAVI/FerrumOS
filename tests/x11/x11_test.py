#!/usr/bin/env python3
"""FerrumOS X11 M1: real Xwayland + real Xlib clients on the native compositor.

Boots a BIOS image with q35 + virtio-gpu + virtio-tablet, starts the shipped
Linux-ABI Wayland compositor, then runs the real Ubuntu 24.04 Xwayland 24.1.6
through the FerrumOS Linux ABI in rootless mode.  A minimal X11 window manager
redirects the X root's subwindows (the prerequisite for Xwayland's rootless
surface realization), and two real X clients draw:

  * `x11-probe` (built here from libX11) paints red/green/blue/white quadrants
    and changes the top-left quadrant to yellow on a key press;
  * `xeyes` paints its eyes.

The gate asserts QMP scanout pixels for both windows, the X11 socket/serial
markers, keyboard delivery through Xwayland -> wl_seat -> X11, and click-to-
raise.  It is not a Weston/Sway/GNOME/KDE/Xorg-parity claim: Xwayland's
rootless mode leaves window management to the compositor, and this milestone
implements the X-side redirect plus compositor-side placement/focus/raise,
not an XWM that mirrors X11 window titles/properties into xdg_toplevels.

Usage:
    python3 tests/x11/x11_test.py
    python3 tests/x11/x11_test.py --keep
    python3 tests/x11/x11_test.py --build-only
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
DISKBIN = os.path.join(BUILD, "diskbin")
X11 = os.path.join(ROOT, "tests", "x11")
STAGE = os.path.join(ROOT, "compat", "x11", "stage")
LOG = os.path.join(BUILD, "x11-test.log")
SHOT = os.path.join(BUILD, "x11-probe.ppm")
SHOT_EYES = os.path.join(BUILD, "x11-xeyes.ppm")
SHOT_RAISE = os.path.join(BUILD, "x11-raise.ppm")

FIXTURES = [
    ("x11-launch", "x11_launch.c", ["-static", "-O2", "-no-pie"]),
    ("x11-procdump", "x11_procdump.c", ["-static", "-O2", "-no-pie"]),
    ("x11-wm", "x11_wm.c", ["-O2", "-lX11", "-lXcomposite"]),
    ("x11-probe", "x11_probe.c", ["-O2", "-lX11"]),
]


class Fail(Exception):
    pass


def build_fixtures(force: bool = False) -> None:
    os.makedirs(DISKBIN, exist_ok=True)
    for name, src, flags in FIXTURES:
        out = os.path.join(DISKBIN, name)
        srcpath = os.path.join(X11, src)
        if not force and os.path.exists(out) and os.path.getmtime(out) >= os.path.getmtime(srcpath):
            continue
        cmd = ["gcc", "-Wall", "-Wextra", "-o", out, srcpath] + flags
        print("  build", name)
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode != 0:
            raise Fail(f"build {name} failed:\n{r.stdout}{r.stderr}")
        if r.stderr.strip():
            print("  " + r.stderr.strip().replace("\n", "\n  "))
    if not os.path.isdir(os.path.join(ROOT, "compat", "x11", "cache", "root")):
        raise Fail(
            "X11 runtime is not fetched; run compat/x11/fetch.sh")
    # Always refresh the staged closure: the fixtures were just (re)built and
    # an old stage would silently put a previous launcher/Xwayland in the
    # image.
    print("  stage compat/x11")
    r = subprocess.run([sys.executable, os.path.join(ROOT, "compat", "x11", "stage.py")],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("stage failed:\n" + r.stdout + r.stderr)


def put(hostfs: str, fs: str, src: str, dst: str) -> None:
    r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"hostfs put {src} -> {dst}:\n{r.stdout}{r.stderr}")


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2):
        if not os.path.exists(path):
            raise Fail(f"missing build artifact {path}; run make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    bindir = os.path.join(STAGE, "bin")
    for name in ("Xwayland", "xkbcomp", "dash", "xeyes",
                 "wayland", "x11-wm", "x11-probe", "x11-launch",
                 "x11-procdump"):
        put(hostfs, fs, os.path.join(bindir, name), "/bin/" + name)
    libdir = os.path.join(STAGE, "lib")
    for name in sorted(os.listdir(libdir)):
        put(hostfs, fs, os.path.join(libdir, name), "/lib/" + name)
    put(hostfs, fs, os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"),
        "/lib64/ld-linux-x86-64.so.2")
    put(hostfs, fs, os.path.join(STAGE, "share", "xkb", "us.xkb"),
        "/share/xkb/us.xkb")

    # The XKB data tree is 290 small files; inject it in one hostfs
    # transaction instead of 290 image opens.
    xkbroot = os.path.join(STAGE, "share", "xkb")
    listfile = os.path.join(work, "xkb.putlist")
    with open(listfile, "w") as f:
        for dirpath, _dirnames, filenames in os.walk(xkbroot):
            for name in sorted(filenames):
                src = os.path.join(dirpath, name)
                rel = os.path.relpath(src, xkbroot)
                if rel in ("us.xkb", "us.xkm"):
                    continue
                f.write(f"{src}\t/share/xkb/{rel}\n")
    r = subprocess.run([hostfs, "--image", fs, "--put-list", listfile],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("hostfs put-list XKB data:\n" + r.stdout + r.stderr)

    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        raise Fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def read_until(s, needle: bytes, timeout: float, transcript: list[bytes]) -> bytes:
    try:
        data = s.serial.read_until(needle, timeout)
    except Exception as e:
        raise Fail(f"timeout waiting for {needle!r}: {e}")
    transcript.append(data)
    return data


def wait_all(s, needle: bytes, timeout: float, transcript: list[bytes]) -> None:
    """Wait for a marker anywhere in the accumulated serial stream."""
    end = time.time() + timeout
    while time.time() < end:
        if needle in bytes(s.serial.all):
            return
        time.sleep(0.05)
    raise Fail(f"marker not seen: {needle!r}")


def all_text(s) -> str:
    return bytes(s.serial.all).decode("latin-1", "replace")


def spawned_pids(s) -> list[str]:
    """Return the Linux pids this gate launched, in spawn order.

    The old diagnostic passed a hardcoded `2 3 4 5 6`, which omitted the
    xeyes process whose stall was being investigated.  Parse the shell's own
    spawn markers instead, excluding the diagnostic itself.
    """
    pids: list[str] = []
    for m in re.finditer(
            r"linux-spawn: pid (\d+) started \((/disk/bin/[^)]+)\)",
            all_text(s)):
        if m.group(2).endswith("/x11-procdump"):
            continue
        pids.append(m.group(1))
    return pids[-5:]


def send_procdump(s) -> bool:
    """Run one procdump sample without bursting the serial line.

    A diagnostic must not turn a slow client into a shell/COM1 failure: pace
    the command, wait for that sample's own `PROCDUMP done`, and keep the
    QEMU-exit error precise.  Returns False if the sample timed out.
    """
    pids = spawned_pids(s)
    if not pids:
        return False
    # Drain a pending prompt so this line is not appended to a previous one.
    s.serial.read_until(b"ferrum:/# ", 2)
    start = len(s.serial.all)
    s.send("linux-spawn /disk/bin/x11-procdump " + " ".join(pids))
    deadline = time.time() + 120
    while time.time() < deadline:
        if b"PROCDUMP done" in bytes(s.serial.all)[start:]:
            s.send("waitmode")
            return True
        rc = s.qemu_exit()
        if rc is not None:
            raise Fail(f"QEMU exited (status {rc}) during procdump: "
                       f"{s.qemu_tail()}")
        time.sleep(0.1)
    print("  procdump did not finish; continuing with the client wait",
          flush=True)
    return False


def last_map(s, width: int, height: int) -> tuple[int, int, int, int, int]:
    text = all_text(s)
    matches = re.findall(
        r"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) y=(-?\d+) "
        r"w=(\d+) h=(\d+)", text)
    for m in reversed(matches):
        if int(m[4]) == width and int(m[5]) == height:
            return (int(m[0]), int(m[1]), int(m[2]), int(m[3]),
                    int(m[4]), int(m[5]))
    raise Fail(f"no WAYLAND-MAP {width}x{height} in transcript")


def run(keep: bool = False, build_only: bool = False) -> None:
    build_fixtures()
    if build_only:
        print("  build-only: fixtures and stage are ready")
        return
    work = tempfile.mkdtemp(prefix="ferrum-x11-")
    s = None
    transcript: list[bytes] = []
    try:
        disk = make_disk(work)
        s = w.Session(disk, virtio=True, keep=keep)
        s.start()
        tee_path = os.environ.get("FERRUM_X11_SERIAL_TEE")
        if tee_path:
            # Diagnostic tee: the gate normally writes the serial only in the
            # finally block, which hides a boot-time hang.  The opt-in tee
            # keeps the transcript readable while the guest is still running.
            def _tee():
                sent = 0
                while True:
                    with s.serial.lock:
                        data = bytes(s.serial.all)
                    if len(data) > sent:
                        with open(tee_path, "ab", buffering=0) as f:
                            f.write(data[sent:])
                        sent = len(data)
                    time.sleep(0.5)
            threading.Thread(target=_tee, daemon=True).start()
        boot = read_until(s, b"ferrum:/# ", 120, transcript)
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot")

        # Opt-in A/B for the AF_UNIX wait-queue implementation.  The gate
        # uses the kernel default; a loaded-host failure can be compared
        # against the legacy polling path without rebuilding.
        waitmode = os.environ.get("FERRUM_X11_WAITMODE")
        if waitmode:
            s.send("waitmode unix " + waitmode)
            read_until(s, b"waitmode: pty=", 10, transcript)

        s.send("linux-spawn /disk/bin/wayland --socket /run/wayland-0")
        ready = read_until(s, b"WAYLAND-READY", 180, transcript)
        if b"WAYLAND-DRM card0" not in ready:
            raise Fail("compositor did not initialise virtio-gpu DRM: "
                       + repr(ready[-1200:]))
        m = re.search(rb"mode=(\d+)x(\d+)", ready)
        if not m:
            raise Fail("compositor did not report a mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        print(f"  compositor ready: {out_w}x{out_h}, DRM card0")

        s.send("linux-spawn /disk/bin/x11-launch xwayland")
        launch = read_until(s, b"X11-LAUNCH mode=xwayland", 300, transcript)
        print("  Xwayland launched")

        # Xwayland's dynamic loader and X server initialisation are CPU-bound
        # under TCG.  Wait for its Wayland connection before starting the WM
        # so the WM's XOpenDisplay retry budget is not spent while the X
        # server is still loading.
        read_until(s, b"WAYLAND-CLIENT", 900, transcript)
        print("  Xwayland connected to the compositor")

        s.send("linux-spawn /disk/bin/x11-launch wm")
        wm = read_until(s, b"X11-WM-READY", 1200, transcript)
        if b"X11-WM-READY" not in wm:
            raise Fail("X11 window manager did not connect: " + repr(wm[-2000:]))
        # The serial console chunks the WM's single printf at the marker, so
        # consume the rest of the line before matching display/root.  The
        # assertion itself stays strict.
        wm += read_until(s, b"\n", 10, transcript)
        wmline = re.search(rb"X11-WM-READY display=(\S+) root=(0x[0-9a-f]+)", wm)
        if not wmline:
            raise Fail("no complete X11-WM-READY line")
        print(f"  X11 WM ready: display={wmline.group(1).decode()} "
              f"root={wmline.group(2).decode()}")

        s.send("linux-spawn /disk/bin/x11-launch probe")
        start = time.time()
        last_report = 0.0
        samples = 0
        while time.time() - start < 900:
            if b"X11-PROBE-READY" in bytes(s.serial.all):
                break
            elapsed = time.time() - start
            if elapsed >= last_report + 30:
                last_report = elapsed
                print(f"  probe wait {int(elapsed)}s", flush=True)
            if samples == 0 and elapsed >= 60:
                samples = 1
                send_procdump(s)
            time.sleep(0.1)
        else:
            tail = bytes(s.serial.all)[-4000:].decode("latin-1", "replace")
            raise Fail("X11 probe did not connect after 900s\n" + tail)
        read_until(s, b"X11-PROBE-REPAINT-DONE", 900, transcript)
        wait_all(s, b"WAYLAND-XWAYLAND-SERIAL", 30, transcript)
        wait_all(s, b"WAYLAND-XWAYLAND-SURFACE", 30, transcript)
        # The X11 surface is the first xwayland_shell surface (the cursor is
        # not one).  Its map is the 320x240 probe window.
        time.sleep(0.5)
        _client, _surface, px, py, pw, ph = last_map(s, 320, 240)
        print(f"  X11 probe surface: {px},{py} {pw}x{ph}")

        s.qmp.screendump(SHOT)
        sw, sh, pix = w.read_ppm(SHOT)
        if (sw, sh) != (out_w, out_h):
            raise Fail(f"screendump {sw}x{sh} != compositor mode {out_w}x{out_h}")
        w.check_rgb(pix, sw, sh, px + 10, py + 10, (255, 0, 0), "probe TL")
        w.check_rgb(pix, sw, sh, px + pw - 10, py + 10, (0, 255, 0), "probe TR")
        w.check_rgb(pix, sw, sh, px + 10, py + ph - 10, (0, 0, 255), "probe BL")
        w.check_rgb(pix, sw, sh, px + pw - 10, py + ph - 10,
                    (255, 255, 255), "probe BR")
        w.check_rgb(pix, sw, sh, px + pw // 2, py + ph // 2,
                    (0, 0, 0), "probe centre")
        print("  PASS probe quadrants + centre from QMP scanout")

        # Keyboard: Xwayland forwards the wl_keyboard event to the focused X
        # window; the probe paints its top-left quadrant yellow.
        s.qmp.key("a")
        key = read_until(s, b"X11-PROBE-KEY", 300, transcript)
        if b"X11-PROBE-KEY-PAINT" not in key:
            more = read_until(s, b"X11-PROBE-KEY-PAINT", 10, transcript)
            key += more
        if b"X11-PROBE-KEY-PAINT" not in key:
            raise Fail("probe did not paint after key: " + repr(key[-1500:]))
        # The X client has drawn, but Xwayland's commit and the compositor's
        # present are asynchronous.  Poll the real scanout for the new frame
        # instead of sleeping a fixed time; the pixel assertion stays exact.
        deadline = time.time() + 15
        while True:
            s.qmp.screendump(SHOT)
            sw, sh, pix = w.read_ppm(SHOT)
            if w.pixel(pix, sw, px + 10, py + 10) == (255, 255, 0):
                break
            if time.time() >= deadline:
                break
            time.sleep(0.25)
        w.check_rgb(pix, sw, sh, px + 10, py + 10, (255, 255, 0), "probe TL after key")
        print("  PASS QMP key -> wl_seat -> Xwayland -> X11 KeyPress -> pixel")

        # Opt-in baseline for the AF_UNIX table and wait-queue counters before
        # xeyes starts, so a later stall can be compared with a known state.
        if os.environ.get("FERRUM_X11_DUMP_EARLY"):
            send_procdump(s)
            time.sleep(0.5)

        # A real third-party X client.  xeyes is 150x100; its cascade slot is
        # the second xwayland surface.
        s.send("linux-spawn /disk/bin/x11-launch xeyes")
        read_until(s, b"X11-LAUNCH mode=xeyes", 20, transcript)
        start = time.time()
        # A quiet TCG host maps xeyes in seconds.  Keep the old long budget
        # available for a loaded host, but fail fast by default instead of
        # spending 15 minutes on a client that is not going to map.
        deadline = start + float(
            os.environ.get("FERRUM_X11_XEYES_TIMEOUT", "300"))
        last_report = 0.0
        samples = 0
        while time.time() < deadline:
            rc = s.qemu_exit()
            if rc is not None:
                tail = bytes(s.serial.all)[-4000:].decode("latin-1", "replace")
                raise Fail(f"QEMU exited (status {rc}) during xeyes wait: "
                           f"{s.qemu_tail()}\n{tail}")
            text = all_text(s)
            surfaces = text.count("WAYLAND-XWAYLAND-SURFACE")
            if surfaces >= 2 and \
               re.search(r"WAYLAND-MAP client=\d+ surface=\d+ x=-?\d+ y=-?\d+ "
                         r"w=150 h=100", text):
                break
            elapsed = time.time() - start
            if elapsed >= last_report + 30:
                last_report = elapsed
                print(f"  xeyes wait {int(elapsed)}s surfaces={surfaces}",
                      flush=True)
            # Bounded guest diagnostics: two samples while the map is
            # outstanding.  The output lands in the serial log; a loaded TCG
            # host that is merely slow is distinguishable from a client that
            # is runnable but not sending MapWindow.
            if samples == 0 and elapsed >= 60:
                samples = 1
                send_procdump(s)
            elif samples == 1 and elapsed >= 180:
                samples = 2
                send_procdump(s)
            time.sleep(0.1)
        else:
            tail = bytes(s.serial.all)[-4000:].decode("latin-1", "replace")
            raise Fail(f"xeyes surface did not map after "
                       f"{int(deadline - start)}s (surfaces={surfaces})\n{tail}")
        _ec, _es, ex, ey, ew, eh = last_map(s, 150, 100)
        print(f"  xeyes surface: {ex},{ey} {ew}x{eh}")
        time.sleep(0.5)
        s.qmp.screendump(SHOT_EYES)
        sw, sh, pix = w.read_ppm(SHOT_EYES)
        white = black = 0
        for y in range(max(0, ey), min(sh, ey + eh), 2):
            for x in range(max(0, ex), min(sw, ex + ew), 2):
                r, g, b = w.pixel(pix, sw, x, y)
                if r > 240 and g > 240 and b > 240:
                    white += 1
                elif r < 16 and g < 16 and b < 16:
                    black += 1
        if white < 200 or black < 200:
            raise Fail(f"xeyes pixels missing: white={white} black={black}")
        print(f"  PASS xeyes pixels: white={white} black={black}")

        # Click the visible bottom-right part of the probe; the compositor's
        # Xwayland policy raises it above xeyes.  Abs events only reach the
        # virtio-tablet after QEMU's pointer is routed to it.
        s.activate_tablet()
        s.tablet(px + pw - 20, py + ph - 20, out_w, out_h)
        # The tablet's absolute motion and the button are separate evdev
        # events; under TCG the motion can still be in flight when a fixed
        # sleep expires.  Wait for the compositor to log the axis event
        # before pressing, so the hit test sees the probe.
        wait_all(s, b"WAYLAND-POINTER", 10, transcript)
        time.sleep(0.5)
        s.qmp.button(True)
        time.sleep(0.2)
        s.qmp.button(False)
        wait_all(s, b"WAYLAND-RAISE", 20, transcript)
        deadline = time.time() + 10
        while True:
            s.qmp.screendump(SHOT_RAISE)
            sw, sh, pix = w.read_ppm(SHOT_RAISE)
            if w.pixel(pix, sw, px + 10, py + 10) == (255, 255, 0):
                break
            if time.time() >= deadline:
                break
            time.sleep(0.25)
        w.check_rgb(pix, sw, sh, px + 10, py + 10, (255, 255, 0),
                    "probe TL after raise")
        print("  PASS click-to-raise: probe above xeyes")

        text = all_text(s)
        required = [
            "xwayland_shell_v1",
            "WAYLAND-XWAYLAND-SURFACE",
            "WAYLAND-XWAYLAND-SERIAL",
            "WAYLAND-INPUT keyboard-focus",
            "X11-WM-READY",
            "X11-PROBE-READY",
            "X11-PROBE-KEY",
            "WAYLAND-RAISE",
        ]
        for marker in required:
            if marker not in text:
                raise Fail(f"missing transcript marker {marker!r}")
        if "X11-WM-FAIL" in text or "X11-PROBE-FAIL" in text:
            raise Fail("client failure marker in transcript")
        for name, path in (("probe", SHOT), ("xeyes", SHOT_EYES),
                           ("raise", SHOT_RAISE)):
            png = path[:-4] + ".png"
            if w.save_png(path, png):
                print(f"  wrote {png}")
        print("  PASS Xwayland rootless + xwayland_shell + x11-probe + xeyes")
    finally:
        if s is not None:
            s.stop()
        else:
            shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                if s is not None:
                    f.write(bytes(s.serial.all))
                else:
                    for part in transcript:
                        f.write(part)
        except OSError:
            pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--build-only", action="store_true")
    args = ap.parse_args()
    print("== FerrumOS X11 M1: Xwayland rootless + real Xlib clients (BIOS, QMP) ==")
    try:
        run(keep=args.keep, build_only=args.build_only)
    except (Fail, w.Fail) as e:
        print(f"  FAIL {e}")
        print(f"  log: {LOG}")
        return 1
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
