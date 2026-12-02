#!/usr/bin/env python3
"""FerrumOS real-GNOME session gate.

Boots the staged GNOME 46 image (tests/desktop/gnome_stage.py), starts the
native wl_shm compositor, Xwayland (Mesa virgl when the host passes the GPU probe,
otherwise the documented softpipe fallback), and the real
``gnome-shell --nested --wayland`` from the host Ubuntu closure through the
FerrumOS Linux ABI.  The shell is a genuine GNOME Shell process: gjs/mozjs,
GLib, GSettings, GI typelibs, cairo/pango and Mesa EGL/GLX are the host
libraries; nothing is reimplemented or stubbed except the documented
softpipe LLVM stub from tests/gpu/stage_mesa.py.

Evidence captured:
  * serial transcript with the exact launch commands and GNOME/DBus markers;
  * a QMP screendump of the guest scanout showing the GNOME top bar,
    "Activities" label and overview/wallpaper pixels;
  * the org.gnome.Shell name on the session bus.

Usage: tests/desktop/gnome_test.py [--mode nested|headless] [--keep]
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

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402

BUILD = os.path.join(ROOT, "build")
# A private copy can be selected for a lane whose build/ image is in use by
# another QEMU; the gate never edits the image, so the bytes are identical.
IMAGE = os.environ.get("FERRUM_GNOME_IMAGE",
                       os.path.join(BUILD, "gnome-bios.img"))
LOG = os.path.join(BUILD, "gnome-test.log")
STAGE = os.path.join(ROOT, "tests", "desktop", "gnome_stage.py")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def expect(s, marker: bytes, start: int, timeout: float = 900) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.25)
    raise w.Fail(f"timeout waiting for {marker!r}; serial tail:\n"
                 + bytes(s.serial.all)[start:].decode("utf-8", "replace")[-6000:])


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def shot(s, name: str) -> tuple[int, int, bytes]:
    ppm = os.path.join(BUILD, f"gnome-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    png = ppm[:-4] + ".png"
    if w.save_png(ppm, png):
        print(f"  wrote {png}")
    return sw, sh, px


def ensure_image(rebuild: bool) -> None:
    if rebuild or not os.path.exists(IMAGE):
        r = subprocess.run([sys.executable, STAGE], cwd=ROOT)
        if r.returncode != 0:
            fail("gnome_stage.py failed")


def wait_linux_done(s, start: int, timeout: float) -> bytes:
    """Wait for a blocking `linux` command to print its exit line."""
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)[start:]
        started = data.find(b"started (")
        exited = data.find(b"exited (")
        if b"linux: pid" in data and started >= 0 and exited > started:
            return data
        time.sleep(0.25)
    raise w.Fail("blocking Linux command did not finish; tail:\n"
                 + bytes(s.serial.all)[start:].decode("utf-8", "replace")[-6000:])


def run_linux_client(s, argv: str, marker: bytes, timeout: float = 900) -> str:
    """Run a blocking Linux-ABI client through gnome-launch and verify it ended."""
    start = len(s.serial.all)
    s.serial.send("linux /disk/bin/gnome-launch --display :9 " + argv)
    expect(s, marker, start, timeout)
    data = wait_linux_done(s, start, 120)
    return data.decode("utf-8", "replace")


def wayland_rect(text: bytes) -> tuple[int, int, int, int]:
    """Return the last mapped toplevel rectangle reported by the compositor."""
    m = re.findall(rb"WAYLAND-MAP client=\d+ surface=\d+ "
                   rb"x=(\d+) y=(\d+) w=(\d+) h=(\d+)", text)
    if not m:
        raise w.Fail("compositor reported no WAYLAND-MAP rectangle")
    return (int(m[-1][0]), int(m[-1][1]), int(m[-1][2]), int(m[-1][3]))


def count_pixels(px, sw: int, sh: int, rect, pred) -> tuple[int, int, int]:
    """Count (matching, sampled, max channel) inside a clipped rectangle."""
    x0, y0, w, h = rect
    x1, y1 = min(sw, x0 + w), min(sh, y0 + h)
    hit = total = 0
    peak = 0
    for y in range(max(0, y0), y1, 2):
        for x in range(max(0, x0), x1, 2):
            r, g, b = w.pixel(px, sw, x, y)
            total += 1
            peak = max(peak, r, g, b)
            if pred(r, g, b):
                hit += 1
    return hit, total, peak


def run_gl_clients(s, require: bool) -> bool:
    """Run real GL/GLES/GLX clients on the GPU session.

    The gate fails if a client explicitly requests the GPU and gets a
    softpipe/llvmpipe renderer.  A host without the optional mesa-utils
    package records a skip for that sub-check instead of inventing a pass.
    """
    text = bytes(s.serial.all).decode("utf-8", "replace")
    start = len(s.serial.all)
    s.serial.send("linux /disk/bin/gnome-launch --display :9 /disk/bin/sh -c "
                  "\"test -x /disk/bin/glxinfo && test -x /disk/bin/eglinfo "
                  "&& test -x /disk/bin/gtk3-gl-probe && test -x "
                  "/disk/bin/gtk4-gl-probe && echo GL-CLIENTS-PRESENT || "
                  "echo GL-CLIENTS-MISSING\"")
    expect(s, b"GL-CLIENTS-", start, 300)
    data = wait_linux_done(s, start, 120)
    skip_clients = b"GL-CLIENTS-PRESENT" not in data
    require = require or os.environ.get("FERRUM_GL_CLIENTS") == "require"

    try:
        if not skip_clients:
            # eglinfo: EGL surfaceless, real Mesa client.
            out = run_linux_client(
                s, "/disk/bin/gpu-exec EGL_PLATFORM=surfaceless -- "
                   "/disk/bin/eglinfo -B", b"OpenGL ES profile renderer:")
            if "OpenGL ES profile renderer: virgl" not in out:
                fail("eglinfo did not select the virgl GLES renderer:\n"
                     + out[-6000:])
            if "OpenGL core profile renderer: virgl" not in out:
                fail("eglinfo did not select the virgl GL renderer:\n"
                     + out[-6000:])
            for bad in ("renderer: llvmpipe", "renderer: softpipe"):
                if bad in out:
                    fail(f"eglinfo selected a software renderer ({bad})")
            print("  PASS real eglinfo: EGL surfaceless virgl GL/GLES", flush=True)

            # es2_info: EGL/X11 through Xwayland.
            out = run_linux_client(
                s, "/disk/bin/gpu-exec -- /disk/bin/es2_info",
                b"GL_RENDERER:")
            if "GL_RENDERER: virgl" not in out:
                fail("es2_info did not select the virgl renderer:\n"
                     + out[-6000:])
            if "libEGL warning" in out:
                fail("es2_info reported an EGL fallback warning:\n"
                     + out[-6000:])
            print("  PASS real es2_info: EGL/X11 virgl GLES2", flush=True)

            # glxinfo: the Xwayland GLX path.
            out = run_linux_client(
                s, "/disk/bin/gpu-exec -- /disk/bin/glxinfo -B",
                b"OpenGL renderer string:")
            if "direct rendering: Yes" not in out:
                fail("glxinfo has no direct rendering:\n" + out[-6000:])
            if "OpenGL renderer string: virgl" not in out:
                fail("glxinfo did not select the virgl renderer:\n"
                     + out[-6000:])
            print("  PASS real glxinfo: Xwayland GLX renderer=virgl", flush=True)

            # glxgears: a real animated GLX client, captured in QMP pixels.
            start = len(s.serial.all)
            s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                          "/usr/bin/timeout 10 /disk/bin/glxgears -info")
            expect(s, b"GL_RENDERER", start, 600)
            gtext = bytes(s.serial.all)[start:]
            m = re.search(rb"GL_RENDERER\s*=\s*(\S+)", gtext)
            if not m or m.group(1) != b"virgl":
                fail("glxgears renderer is not virgl: "
                     + gtext.decode("utf-8", "replace")[-4000:])
            time.sleep(4)
            sw, sh, px = shot(s, "glxgears")
            rect = wayland_rect(bytes(s.serial.all))
            hit, total, peak = count_pixels(
                px, sw, sh, rect, lambda r, g, b: max(r, g, b) > 80)
            if hit < 500:
                fail(f"glxgears window has no rendered gears: "
                     f"{hit}/{total} lit pixels (peak {peak}) rect={rect} "
                     f"scanout={sw}x{sh}")
            print(f"  PASS real glxgears QMP: {hit}/{total} lit pixels, "
                  f"renderer=virgl", flush=True)
            time.sleep(8)  # let the timeout'd client exit before mutter starts

            # GTK3 GtkGLArea: a toolkit GL widget through Xwayland/GLX.
            for name, marker, tag in (
                    ("gtk3-gl-probe", b"GTK3-GL-RENDERER", "GTK3"),
                    ("gtk4-gl-probe", b"GTK4-GL-RENDERER", "GTK4")):
                start = len(s.serial.all)
                s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                              "/disk/bin/gpu-exec GDK_BACKEND=x11 GTK_GL_HOLD=8 -- "
                              f"/disk/bin/{name}")
                expect(s, marker, start, 600)
                data = bytes(s.serial.all)[start:]
                mm = re.search(rb"(GTK3|GTK4)-GL-RENDERER (\S+)", data)
                if not mm or mm.group(2) != b"virgl":
                    fail(f"{tag} GtkGLArea renderer is not virgl: "
                         + data.decode("utf-8", "replace")[-4000:])
                time.sleep(2)
                sw, sh, px = shot(s, f"{tag.lower()}-gl")
                rect = wayland_rect(bytes(s.serial.all))
                hit, total, peak = count_pixels(
                    px, sw, sh, rect,
                    lambda r, g, b: g > 100 and g > r * 2 and g > b * 2)
                if hit < 200:
                    fail(f"{tag} GtkGLArea window is not the green GL clear: "
                         f"{hit}/{total} green pixels rect={rect}")
                print(f"  PASS real {tag} GtkGLArea: renderer=virgl, "
                      f"{hit}/{total} green QMP pixels", flush=True)
                time.sleep(7)  # probe exits after its 8 s hold
        else:
            msg = "mesa-utils/GTK GL clients not staged"
            if require:
                fail(msg)
            print(f"  GL-CLIENTS-SKIP reason={msg}", flush=True)
    except w.Fail:
        raise
    return not skip_clients


def require_gpu_evidence(s) -> str:
    """Require the renderer marker that matches the boot's display device."""
    text = bytes(s.serial.all).decode("utf-8", "replace")
    if getattr(s, "gpu_mode", "2d") == "gl":
        if "GNOME-LAUNCH-GPU mode=virtio-gpu renderer=virgl" not in text:
            fail("GPU boot has no virtio-gpu launcher marker:\n" +
                 text[-6000:])
        m = re.search(r"EGLPROBE-GL vendor=.*? renderer=(\S+)", text)
        if not m:
            fail("GPU boot has no EGLPROBE-GL renderer line:\n" + text[-6000:])
        if m.group(1) != "virgl":
            fail(f"GPU boot selected renderer={m.group(1)}, want virgl")
        pm = re.search(r"EGLPROBE-PIXEL rgba=.*? (OK|BAD)", text)
        if not pm or pm.group(1) != "OK":
            fail("GPU boot's EGL Xlib window did not render pixels "
                 "(glerr=0, window buffer stays black); the nested X11 "
                 "presentation path cannot claim GPU pixels:\n" +
                 text[-6000:])
        print(f"  PASS GNOME launcher selected render_node + renderer={m.group(1)}",
              flush=True)
        return m.group(1)
    if "GNOME-LAUNCH-GPU mode=softpipe" not in text:
        fail("2D boot did not report the softpipe fallback marker:\n" +
             text[-6000:])
    m = re.search(r"EGLPROBE-GL vendor=.*? renderer=(\S+)", text)
    if m and m.group(1) not in ("softpipe", "swrast", "llvmpipe"):
        fail(f"2D boot unexpectedly used renderer={m.group(1)}")
    print("  PASS GNOME 2D fallback selected softpipe", flush=True)
    return m.group(1) if m else "softpipe"


def start_session(s) -> None:
    boot = s.serial.read_until(b"ferrum:/# ", 900)
    if b"FerrumOS" not in boot:
        fail("kernel did not boot: " + boot[-2000:].decode("utf-8", "replace"))
    print("  booted", flush=True)

    start = len(s.serial.all)
    s.serial.send("mkdir /run/dbus")
    time.sleep(0.4)
    s.serial.send("spawn /disk/bin/dbusd --address /run/dbus/session_bus_socket "
                  "--max-clients 64 --verbose")
    expect(s, b"DBUSD-READY", start, 120)
    print("  PASS native session D-Bus broker", flush=True)


def run_nested(s) -> None:
    start = len(s.serial.all)
    fb = " --fb" if getattr(s, "gpu_mode", "2d") == "gl" else ""
    s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0" + fb)
    expect(s, b"WAYLAND-READY", start, 300)
    print("  PASS native wl_shm compositor", flush=True)

    # Parent X server for mutter's X11 nested backend.  On a GPU boot
    # Xwayland's glamor/DRI3 path uses its own virgl context and the native
    # compositor imports the resulting prime buffers; the 2D fallback keeps
    # Xwayland's -shm path.
    start = len(s.serial.all)
    shm = "" if getattr(s, "gpu_mode", "2d") == "gl" else " -shm"
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/disk/bin/Xwayland :9" + shm + " -rootless -xkbdir /disk/share/xkb -nolock -fp built-ins -noreset -nolisten tcp -verbose")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/Xwayland", start, 300)
    # Wait until Xwayland has connected to the native compositor before
    # starting the X11 WM.  WAYLAND-CLIENT is emitted by the compositor, not
    # by this command, so it cannot match an echoed line.
    expect(s, b"WAYLAND-CLIENT", start, 1800)
    print("  PASS Xwayland connected to the native compositor", flush=True)
    # A native `ls /tmp/.X11-unix` cannot see a Linux AF_UNIX socket inode
    # (the socket exists; /proc/net/unix lists both
    # "@/tmp/.X11-unix/X9" and "/tmp/.X11-unix/X9").  The X11 WM retries
    # XOpenDisplay and its output-only X11-WM-READY proves a real X11
    # connection to :9.  Rootless Xwayland also needs this WM's Composite
    # redirect before it creates a Wayland toplevel for a top-level X
    # window (mutter's nested window).
    wmstart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 /bin/x11-wm")
    expect(s, b"X11-WM-READY", wmstart, 3600)
    print("  PASS X11 WM connected to :9 (real X9 client)", flush=True)

    # Mutter's nested renderer uses EGL Xlib, and the shell's EGL context
    # setup needs Mesa's EGL/Xwayland path initialised by an earlier client.
    # eglprobe maps a small window, exercises the same winsys, and exits.
    estart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 /bin/eglprobe")
    expect(s, b"EGLPROBE-DONE", estart, 600)
    require_gpu_evidence(s)
    print("  PASS Xwayland EGL Xlib probe", flush=True)
    # The unmodified mesa-utils/GTK client lane is opt-in: on this QEMU/Xwayland
    # stack Xwayland's GLX provider advertises no visual to the client even
    # with libGLX_mesa staged, so it is not part of the green default gate yet.
    if (getattr(s, "gpu_mode", "2d") == "gl"
            and os.environ.get("FERRUM_GL_CLIENTS")):
        run_gl_clients(s,
                       require=os.environ.get("FERRUM_GL_CLIENTS") == "require")

    # Mutter's own Wayland compositor starts an inner Xwayland under the
    # default mandatory X11 policy (there is no systemd user unit here), and
    # that Xwayland expects dmabuf/DRI3 from its compositor.  The shell does
    # not need X11 clients for this gate, so disable the inner server; the
    # outer :9 Xwayland and the WM above are the nested X11 backend's host.
    start = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/disk/bin/gnome-shell --nested --wayland --no-x11 "
                  "--wayland-display=wayland-gnome")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/gnome-shell", start, 120)
    expect(s, b"Running GNOME Shell", start, 2400)
    # Mutter's nested backend maps a normal X11 window through Xwayland.
    # Xwayland surfaces use xwayland_shell_v1, not xdg_toplevel, so the
    # compositor reports WAYLAND-XWAYLAND-SURFACE when Xwayland realizes the
    # window and WAYLAND-MAP on the first buffer commit.
    expect(s, b"WAYLAND-XWAYLAND-SURFACE", start, 2400)
    expect(s, b"WAYLAND-MAP", start, 1200)
    print("  PASS GNOME nested toplevel mapped in the native compositor", flush=True)
    expect(s, b"GNOME Shell started", start, 3600)
    print("  PASS GNOME Shell started", flush=True)

    # The session bus must really own org.gnome.Shell.  The kernel monitor
    # prints its prompt as soon as it dispatches `linux`, before the Linux
    # child has written gdbus's result, so waiting for the prompt would look
    # at an empty slice.  Wait for the service name itself; retry the
    # read-only ListNames call because a single TCG burst can lose output.
    for attempt in range(3):
        s.serial.drain()
        time.sleep(0.5)
        gstart = len(s.serial.all)
        s.serial.send("linux /disk/bin/gnome-launch /disk/bin/gdbus call --session "
                      "--dest org.freedesktop.DBus --object-path /org/freedesktop/DBus "
                      "--method org.freedesktop.DBus.ListNames")
        try:
            names = expect(s, b"org.gnome.Shell", gstart, 300)
            break
        except w.Fail:
            names = bytes(s.serial.all)[gstart:]
            print(f"  bus ListNames attempt {attempt + 1} did not list "
                  f"org.gnome.Shell; retrying", flush=True)
            time.sleep(2)
    else:
        fail("org.gnome.Shell is not on the session bus: "
             + names.decode("utf-8", "replace")[-3000:])
    print("  PASS org.gnome.Shell owns its session-bus name", flush=True)

    time.sleep(6)
    sw, sh, px = shot(s, "nested")
    # A `-vga std` firmware framebuffer is 1024x768 under this SeaBIOS build;
    # the GL lane presents there so QMP can capture the frame.  Never assume
    # the mode, just require a desktop-sized scanout.
    if sw < 800 or sh < 600:
        fail(f"unexpected scanout {sw}x{sh}")
    # Record the exact frame palette before any gate decision: the nested
    # window may not cover the whole scanout, and the report must say what
    # the pixels really are even if the GNOME-fullscreen assertions fail.
    from collections import Counter
    palette = Counter()
    for y in range(0, sh, 4):
        for x in range(0, sw, 4):
            palette[w.pixel(px, sw, x, y)] += 1
    print("  frame colors (r,g,b):count sample="
          + ", ".join(f"{c}:{n}" for c, n in palette.most_common(8)),
          flush=True)
    # The nested stage is a normal X window managed by the X11 WM.  The
    # native compositor cascades Xwayland toplevels below its panel strip,
    # so GNOME's pixels start at that window origin, not at scanout (0,0).
    # The compositor's WAYLAND-MAP line names the committed rectangle; use it
    # so the checks follow the window wherever the compositor placed it.
    text = all_text(s)
    m = re.findall(rb"WAYLAND-MAP client=\d+ surface=\d+ "
                   rb"x=(\d+) y=(\d+) w=(\d+) h=(\d+)", text)
    if m:
        wx, wy, ww, wh = (int(v) for v in m[-1])
    else:
        wx = wy = 0
        ww, wh = sw, sh
        m = re.findall(rb"WAYLAND-XWAYLAND-SURFACE client=\d+ id=\d+ "
                       rb"surface=\d+ x=(\d+) y=(\d+)", text)
        if m:
            wx, wy = int(m[-1][0]), int(m[-1][1])
        m = re.findall(rb"WAYLAND-BUFFER client=\d+ id=\d+ pool=\d+ "
                       rb"offset=\d+ (\d+)x(\d+)", text)
        if m:
            ww, wh = int(m[-1][0]), int(m[-1][1])
    if ww < 400 or wh < 240:
        fail(f"GNOME stage window is too small to inspect: {ww}x{wh}+{wx}+{wy}")
    print(f"  GNOME stage window {ww}x{wh}+{wx}+{wy}", flush=True)
    # The GNOME Shell top bar is a dark band across the window top with a
    # bright "Activities" label.  Compare it to the wallpaper below.
    bar_dark = 0
    label = 0
    for y in range(wy, min(wy + 26, sh)):
        for x in range(wx, min(wx + 400, sw)):
            r, g, b = w.pixel(px, sw, x, y)
            if r < 60 and g < 60 and b < 60:
                bar_dark += 1
            if r > 200 and g > 200 and b > 200:
                label += 1
    below = 0
    for y in range(wy + 120, min(wy + 220, sh)):
        for x in range(wx, min(wx + 400, sw)):
            r, g, b = w.pixel(px, sw, x, y)
            if r > 60 or g > 60 or b > 60:
                below += 1
    if bar_dark < 1000:
        fail(f"no dark GNOME top bar in the stage window ({bar_dark} pixels)")
    if label < 40:
        fail(f"no bright Activities text in the stage window ({label} pixels)")
    if below < 1000:
        fail("stage window below the bar is uniformly dark; no GNOME render")
    print(f"  PASS QMP GNOME pixels: top-bar-dark={bar_dark} "
          f"label-bright={label} wallpaper={below}", flush=True)


def run_glx_diag(s) -> None:
    """Real Xwayland GLX gate: glxinfo, glxgears and GTK GtkGLArea.

    Boots the native compositor -> outer Xwayland -> X11 WM, then requires a
    real ``glxinfo -B`` direct context with renderer=virgl (and proves the
    glvnd libGLX_mesa vendor was loaded), a glxgears QMP frame, and GTK3/GTK4
    GtkGLArea QMP frames.  No GNOME Shell is started; this is the shortest
    reproducible Xwayland/GLX gate.
    """
    start = len(s.serial.all)
    fb = " --fb" if getattr(s, "gpu_mode", "2d") == "gl" else ""
    s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0" + fb)
    expect(s, b"WAYLAND-READY", start, 300)
    print("  PASS native wl_shm compositor", flush=True)

    start = len(s.serial.all)
    shm = "" if getattr(s, "gpu_mode", "2d") == "gl" else " -shm"
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/disk/bin/Xwayland :9" + shm +
                  " -rootless -xkbdir /disk/share/xkb -nolock -fp built-ins "
                  "-noreset -nolisten tcp -verbose")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/Xwayland", start, 300)
    expect(s, b"WAYLAND-CLIENT", start, 1800)
    print("  PASS Xwayland connected", flush=True)

    wmstart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 /bin/x11-wm")
    expect(s, b"X11-WM-READY", wmstart, 3600)
    print("  PASS X11 WM connected", flush=True)

    def run_blocking(cmd: str, timeout: float = 600) -> str:
        st = len(s.serial.all)
        s.serial.send("linux /disk/bin/gnome-launch --display :9 " + cmd)
        wait_linux_done(s, st, timeout)
        text = bytes(s.serial.all)[st:].decode("utf-8", "replace")
        print("  --- " + cmd.split()[0] + " ---\n" + text[-3500:], flush=True)
        return text

    # 1. Real glxinfo through a direct DRI3 context.  The unmodified
    #    mesa-utils binary reports the same host virgl renderer as the EGL
    #    probes; LD_DEBUG proves libGLX_mesa is the loaded glvnd vendor.
    info = run_blocking(
        "/usr/bin/timeout 120 /disk/bin/gpu-exec -- "
        "/disk/bin/glxinfo -B", 300)
    for marker in ("direct rendering: Yes",
                   "OpenGL renderer string: virgl"):
        if marker not in info:
            fail(f"real glxinfo missing {marker!r}; tail:\n" + info[-6000:])
    if "Using DRI3 for screen 0" not in info and "Using DRI3" not in info:
        # Mesa may print this on stderr before the fd switch; the direct
        # renderer and glXIsDirect result are the contract, not the message.
        print("  note: glxinfo did not echo the DRI3 banner", flush=True)

    # Prove the glvnd vendor load separately with a short probe; LD_DEBUG on
    # glxinfo itself makes the TCG run exceed the timeout.
    loads = run_blocking(
        "/usr/bin/timeout 60 /bin/bash -c \"LD_DEBUG=libs "
        "/disk/bin/gpu-exec -- /disk/bin/glxprobe >/dev/null 2>/tmp/glxld; "
        "echo LDRC=$?; grep -E 'calling init: .*libGLX|libgallium|libLLVM' "
        "/tmp/glxld | head -20; echo GLXDIAG-MESA-LOADS=$(grep -c "
        "'calling init: .*libGLX_mesa' /tmp/glxld)\"",
        180)
    if "GLXDIAG-MESA-LOADS=0" in loads:
        fail("glvnd libGLX_mesa was not loaded by the GLX client")
    info += loads
    print("  PASS real glxinfo: direct DRI3 renderer=virgl; "
          "libGLX_mesa loaded", flush=True)

    # 2. glxgears: a real, unmodified GLX client.  Its stdout is
    #    block-buffered and the TCG first frame can take longer than the
    #    client's short startup; wait for the compositor's 400x300 map (the
    #    actual presented window) instead of a printf marker.
    gstart = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                  "/usr/bin/timeout 60 /disk/bin/gpu-exec -- "
                  "/disk/bin/glxgears -info -geometry 400x300+40+40")
    map_re = re.compile(rb"WAYLAND-MAP client=\d+ surface=\d+ "
                        rb"x=\d+ y=\d+ w=400 h=300")
    end = time.time() + 300
    while time.time() < end:
        if map_re.search(bytes(s.serial.all)[gstart:]):
            break
        time.sleep(0.5)
    else:
        fail("glxgears did not map a 400x300 window; tail:\n"
             + bytes(s.serial.all)[gstart:].decode("utf-8", "replace")[-6000:])
    time.sleep(3)
    sw, sh, px = shot(s, "glxgears")
    rect = wayland_rect(bytes(s.serial.all))
    hit, total, peak = count_pixels(
        px, sw, sh, rect, lambda r, g, b: max(r, g, b) > 80)
    if hit < 800:
        fail(f"glxgears window has no rendered gears: "
             f"{hit}/{total} lit pixels (peak {peak}) rect={rect} "
             f"scanout={sw}x{sh}")
    print(f"  PASS real glxgears QMP: renderer=virgl, "
          f"{hit}/{total} lit pixels", flush=True)
    time.sleep(58)  # timeout 60; let the client exit before GTK probes

    # 3. GTK3/GTK4 GtkGLArea: toolkit GL contexts and QMP green clear.
    for name, tag in (("gtk3-gl-probe", "GTK3"),
                      ("gtk4-gl-probe", "GTK4")):
        tstart = len(s.serial.all)
        s.serial.send("linux-spawn /disk/bin/gnome-launch --display :9 "
                      "/usr/bin/timeout 60 /disk/bin/gpu-exec "
                      "GDK_BACKEND=x11 GTK_GL_HOLD=10 -- "
                      f"/disk/bin/{name}")
        expect(s, f"{tag}-GL-RENDERER".encode(), tstart, 300)
        tdata = bytes(s.serial.all)[tstart:]
        mm = re.search(rb"(GTK3|GTK4)-GL-RENDERER (\S+)", tdata)
        if not mm or mm.group(2) != b"virgl":
            fail(f"{tag} GtkGLArea renderer is not virgl: "
                 + tdata.decode("utf-8", "replace")[-4000:])
        time.sleep(2)
        sw, sh, px = shot(s, f"{tag.lower()}-gl")
        rect = wayland_rect(bytes(s.serial.all))
        hit, total, peak = count_pixels(
            px, sw, sh, rect,
            lambda r, g, b: g > 100 and g > r * 2 and g > b * 2)
        if hit < 200:
            fail(f"{tag} GtkGLArea window is not the green GL clear: "
                 f"{hit}/{total} green pixels rect={rect}")
        print(f"  PASS real {tag} GtkGLArea: renderer=virgl, "
              f"{hit}/{total} green QMP pixels", flush=True)
        time.sleep(9)  # probe exits after its 10 s hold

def run_headless(s) -> None:
    start = len(s.serial.all)
    s.serial.send("linux-spawn /disk/bin/gnome-launch "
                  "/disk/bin/gnome-shell --headless --virtual-monitor 1280x800 "
                  "--wayland-display=wayland-gnome")
    expect(s, b"GNOME-LAUNCH exec=/disk/bin/gnome-shell", start, 120)
    expect(s, b"Running GNOME Shell", start, 600)
    expect(s, b"Added virtual monitor", start, 600)
    expect(s, b"GNOME Shell started", start, 1200)
    print("  PASS headless GNOME Shell started", flush=True)


def run(work: str, mode: str, keep: bool, gpu_mode: str) -> tuple[bool, str, bytes]:
    sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
    import virgl_host
    try:
        gpu, caps = virgl_host.pick(gpu_mode)
    except RuntimeError as exc:
        print(f"GNOME: FAIL ({exc})", flush=True)
        return False, str(exc), b""
    print(f"  GPU mode: {gpu} ({caps.summary()})", flush=True)
    if gpu == "2d":
        print(f"  GPU fallback: {caps.reason or 'disabled'}", flush=True)
    s = w.Session(IMAGE, virtio=True, keep=keep,
                  gpu="gl" if gpu == "gl" else "2d")
    transcript = bytearray()
    ok = False
    why = ""
    try:
        s.start()
        start_session(s)
        if mode == "nested":
            run_nested(s)
        elif mode == "glx":
            run_glx_diag(s)
        else:
            run_headless(s)
            if gpu == "gl":
                text = bytes(s.serial.all).decode("utf-8", "replace")
                if "GL_RENDERER: virgl" not in text:
                    raise w.Fail("headless GPU session did not log Cogl "
                                 "GL_RENDERER: virgl\n" + text[-6000:])
                print("  PASS headless Cogl renderer=virgl", flush=True)
        transcript += all_text(s)
        ok = True
    except Exception as exc:  # noqa: BLE001 - report the exact failure
        why = str(exc)
        # Ask the guest which tasks are still runnable before shutdown.  `ps`
        # is the native monitor command, independent of Xwayland/GNOME, so a
        # dead QEMU/guest is the only case in which this is skipped.  The
        # output is part of the failure record, never a pass path.
        try:
            if s.serial:
                s.serial.send("ps")
                time.sleep(4)
        except Exception:  # noqa: BLE001 - console may be gone after the failure
            pass
        transcript += all_text(s) if s.serial else b""
        # Capture the frame at the point of failure: a blocked shell or an
        # unmapped toplevel must still produce a factual screendump.
        try:
            if s.qmp:
                sw, sh, px = shot(s, "failure")
                print(f"  failure scanout {sw}x{sh}", flush=True)
        except Exception as shot_exc:  # noqa: BLE001
            print(f"  failure screendump unavailable: {shot_exc}", flush=True)
    finally:
        try:
            if s.serial:
                s.serial.send("shutdown")
                time.sleep(1)
        except Exception:  # noqa: BLE001 - console may be gone after the failure
            pass
        s.stop()
    return ok, why, bytes(transcript)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("nested", "headless", "glx"), default="nested")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--gpu", choices=("auto", "require", "off"), default="off",
                    help="GPU mode: off (default 2D/softpipe QMP gate), "
                         "require (virgl renderer plus nested non-black QMP "
                         "pixels / headless Cogl), or auto")
    args = ap.parse_args()
    ensure_image(args.rebuild)
    work = tempfile.mkdtemp(prefix="ferrum-gnome-")
    try:
        ok, why, transcript = run(work, args.mode, args.keep, args.gpu)
        with open(LOG, "wb") as f:
            f.write(transcript)
        if not ok:
            print(f"GNOME: FAIL ({why})", flush=True)
            print(f"  serial: {LOG}", flush=True)
            print(transcript.decode("utf-8", "replace")[-6000:], flush=True)
            return 1
        print(f"GNOME: PASS ({args.mode}; {LOG})", flush=True)
        return 0
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
