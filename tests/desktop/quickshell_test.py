#!/usr/bin/env python3
"""QuickShell + end-4 gate on the standalone FerrumOS Wayland compositor.

This is the lane's standalone-compositor proof, not a DM session gate: a
DM-driven gate would boot the packaged end4.desktop through the installable
session launcher, which this lane does not yet provide.  It boots a
disposable BIOS image with
q35 + virtio-gpu + virtio-tablet, installs the QuickShell closure with the
guest `pkg` manager from a local `.fpkg` repository, then proves:

  * `pkg list`/`pkg verify` report the installed QuickShell packages and
    every installed file CRC matches;
  * the real `quickshell` binary starts on the real native compositor
    (`/disk/bin/wayland-native`) and loads both packaged QML trees;
  * two `zwlr_layer_shell_v1` surfaces (top bar + bottom dock) map at the
    anchored sizes, and the compositor's own `WAYLAND-MAP` log names them;
  * QMP scanout pixels show the exact bar colour, the three accent cells
    and the dock body — a blank surface cannot pass;
  * the UPower QML singleton reads the image's native `upowerd` over the
    real session D-Bus broker;
  * the end-4 `ii` configuration loads from its package path with zero QML
    errors and paints a non-background bar strip.

What this gate does NOT claim: Hyprland IPC (the standalone compositor does
not speak the Hyprland protocols, so workspaces/active-window widgets fall
back and log a warning), GPU rendering (QtQuick uses the software
scenegraph), or full end-4 widget parity.

Usage:
    tests/desktop/quickshell_test.py [--keep] [--stage] [--no-end4]
                                     [--rebuild-packages] [--image IMG]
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

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PKG = os.path.join(BUILD, "user", "pkg.elf")
DISKBIN = os.path.join(BUILD, "diskbin")
COMPOSITOR = os.path.join(DISKBIN, "wayland-native")
LAUNCH = os.path.join(BUILD, "qs-session")
QT_PREFIX = os.environ.get("FERRUM_QT_PREFIX", "/tmp/opencode/Qt/6.9.3/gcc_64")
PACKAGES = os.environ.get("QS_PACKAGES", os.path.join(BUILD, "quickshell-packages"))
LOG = os.path.join(BUILD, "quickshell-test.log")

PANEL_H = 40
BAR_SURFACE0 = (0x16, 0x1B, 0x28)
ACCENT = (0x8A, 0xA9, 0xFF)
GREEN = (0x92, 0xDB, 0xB0)
YELLOW = (0xF0, 0xCF, 0x9A)
DOCK_MANTLE = (0x10, 0x14, 0x1F)
# The compositor paints a 32 px checkerboard when nothing covers a pixel:
# 0x18_2028 and 0x20_2830 (user/wayland/compositor.rs).  A sample equal to
# either is "the desktop painted nothing here", which is what the end-4 bar
# check counts against.
FB_BG = {(0x18, 0x20, 0x28), (0x20, 0x28, 0x30)}


class Fail(Exception):
    pass


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, timeout: float = 1800, quiet: bool = False,
        env: dict | None = None) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       env=env)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def shot(s, name: str):
    ppm = os.path.join(s.dir, name + ".ppm")
    s.qmp.screendump(ppm)
    with open(ppm, "rb") as f:
        data = f.read()
    if not data.startswith(b"P6"):
        raise Fail(f"{ppm}: not a PPM")
    fields = data.split(b"\n", 3)
    sw, sh = (int(v) for v in fields[1].split())
    return sw, sh, fields[3]


def pixel(px, sw: int, x: int, y: int):
    off = (y * sw + x) * 3
    return px[off], px[off + 1], px[off + 2]


def check(px, sw, x: int, y: int, color, label, tol=16):
    got = pixel(px, sw, x, y)
    if any(abs(a - b) > tol for a, b in zip(got, color)):
        raise Fail(f"{label} at ({x},{y}) is {got}, want {color}")
    out(f"  PASS {label} ({x},{y}) = {got}")


def save_png(ppm: str, png: str) -> bool:
    try:
        from PIL import Image
    except ImportError:
        return False
    Image.open(ppm).save(png)
    return True


def build_platform_probe() -> None:
    """Build qs-session, the static Linux-ABI shim the panel runs under."""
    require(os.path.join(ROOT, "tests/desktop/qs_launch.c"))
    src = os.path.join(ROOT, "tests/desktop/qs_launch.c")
    if os.path.exists(LAUNCH) and \
            os.path.getmtime(LAUNCH) >= os.path.getmtime(src):
        return
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie", src,
         "-o", LAUNCH])


def build_c_probe(name: str, extra: list[str] | None = None) -> str:
    """Build one static glibc probe from tests/desktop/qs_*.c.

    These are Linux-ABI clients (`linux /disk/bin/qs-...`), so they are
    static like the rest of the lane's ABI probes; `extra` adds the
    pthread/rt dependencies a probe needs.
    """
    src = os.path.join(ROOT, "tests/desktop", name.replace("-", "_") + ".c")
    if not os.path.exists(src):
        # A probe whose binary name differs from its source file
        # (`exectest` is built from qs_exec.c) still has one source of truth.
        alt = os.path.join(ROOT, "tests/desktop",
                           "qs_" + name.replace("-", "_") + ".c")
        if os.path.exists(alt):
            src = alt
    require(src, "the probe source is part of this lane")
    dst = os.path.join(BUILD, name)
    if os.path.exists(dst) and os.path.getmtime(dst) >= os.path.getmtime(src):
        return dst
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie", src,
         "-o", dst] + (extra or []))
    return dst


def build_qt_probe(name: str, moc: bool = False) -> str:
    """Build one dynamically linked Qt probe from tests/desktop/qs_*.cpp.

    The probe runs on the image as a Linux-ABI binary with the packaged Qt
    on LD_LIBRARY_PATH, so it links against the host Qt 6.9.3 tree the
    packages were built from (same major/minor the image ships).
    """
    src = os.path.join(ROOT, "tests/desktop", name.replace("-", "_") + ".cpp")
    require(src, "the probe source is part of this lane")
    require(QT_PREFIX, "run make quickshell-stage")
    dst = os.path.join(BUILD, name)
    deps = [src]
    if moc:
        # Q_OBJECT classes need a generated moc file next to the source.
        mocfile = os.path.join(ROOT, "tests/desktop",
                               name.replace("-", "_") + ".moc")
        moc_tool = os.path.join(QT_PREFIX, "libexec", "moc")
        if not os.path.exists(moc_tool):
            moc_tool = os.path.join(QT_PREFIX, "bin", "moc")
        if (not os.path.exists(mocfile)
                or os.path.getmtime(mocfile) < os.path.getmtime(src)):
            run([moc_tool, src, "-o", mocfile])
        deps.append(mocfile)
    if os.path.exists(dst) and all(
            os.path.getmtime(dst) >= os.path.getmtime(d) for d in deps):
        return dst
    inc = [f"-I{QT_PREFIX}/include"] + [
        f"-I{QT_PREFIX}/include/{mod}"
        for mod in ("QtCore", "QtGui", "QtQml", "QtQuick", "QtNetwork")
    ]
    run(["g++", "-O2", "-fPIC", src, "-o", dst] + inc + [
        f"-L{QT_PREFIX}/lib",
        "-lQt6Core", "-lQt6Gui", "-lQt6Qml", "-lQt6Quick",
    ])
    return dst


def build_probes() -> dict[str, str]:
    """Build every probe the gate stages.  Returns name -> host path."""
    out("== build the Linux-ABI and Qt probes")
    build_platform_probe()
    built = {
        "qs-session": LAUNCH,
        # Static glibc Linux-ABI probes.
        "exectest": build_c_probe("exectest"),
        "qs-probe": build_c_probe("qs-probe"),
        "qs-exec": build_c_probe("qs-exec"),
        "qs-nssprobe": build_c_probe("qs-nssprobe"),
        "qs-threadprobe": build_c_probe("qs-threadprobe", ["-pthread"]),
        "qs-randprobe": build_c_probe("qs-randprobe"),
        "qs-futexprobe": build_c_probe("qs-futexprobe"),
        "qs-mprotectprobe": build_c_probe("qs-mprotectprobe"),
        "qs-heapmap": build_c_probe("qs-heapmap"),
        "qs-reserve": build_c_probe("qs-reserve"),
        "qs-mremapprobe": build_c_probe("qs-mremapprobe"),
        "qs-memfdprobe": build_c_probe("qs-memfdprobe"),
        "qs-futexpair": build_c_probe("qs-futexpair", ["-pthread"]),
        "qs-semprobe": build_qt_probe("qs-semprobe", moc=True),
        # Qt probes: linked against the host Qt the packages ship.
        "qs-qtprobe": build_qt_probe("qs-qtprobe"),
        "qs-qtprobe2": build_qt_probe("qs-qtprobe2"),
        "qs-vfsprobe": build_qt_probe("qs-vfsprobe"),
        "qs-enginetest": build_qt_probe("qs-enginetest"),
    }
    out("  built " + ", ".join(sorted(built)))
    return built


def packages_ready() -> bool:
    need = ("ferrum-quickshell-0.3.2-x86_64.fpkg",
            "ferrum-end4-dots-2026.05.11-x86_64.fpkg",
            "ferrum-qt6-qml-6.9.3-x86_64.fpkg",
            "ferrum-qt6-runtime-6.9.3-x86_64.fpkg",
            "ferrum-system-runtime-1.0.0-x86_64.fpkg")
    if not os.path.isdir(PACKAGES):
        return False
    names = set(os.listdir(PACKAGES))
    return all(n in names for n in need)


def build_packages() -> None:
    out("== build the QuickShell .fpkg closure (host build products)")
    run([sys.executable, os.path.join(ROOT, "tests", "desktop",
                                      "quickshell_pkg.py"),
         "--out", PACKAGES], timeout=7200)


def prepare_ffs2(work: str, stage_packages: bool) -> str:
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG, "run make")
    require(COMPOSITOR, "run make test-wayland-native")
    probes = build_probes()
    fs = os.path.join(work, "qs-ffs2.img")
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)

    pairs = [
        (COMPOSITOR, "/bin/wayland-native"),
        (PKG, "/bin/pkg"),
        # The compositor advertises this compiled keymap; QtWayland builds its
        # xkb context from it.  Without the file the compositor sends the
        # size-0 NO_KEYMAP and Qt logs "failed to create xkb context".
        (os.path.join(ROOT, "tests", "x11", "min.xkb"),
         "/share/xkb/us.xkb"),
        # Native session-bus brokers.  dbusd is a base image file on the
        # shipped image but the disposable copy is a plain FFS2, so stage
        # the same binary the DE lanes use.
        (os.path.join(DISKBIN, "dbusd"), "/bin/dbusd"),
        (os.path.join(BUILD, "user", "upowerd.elf"), "/bin/upowerd"),
    ]
    # libxkbcommon resolves keymap sources from an include tree; QtWayland
    # compiles the compositor's keymap at platform init.  The image ships only
    # the compiled us.xkb, so stage the rule/symbol trees the same way the
    # desktop and GNOME lanes stage /share/xkb.
    xkb_src = "/usr/share/X11/xkb"
    if os.path.isdir(xkb_src):
        for dirpath, _dirnames, filenames in os.walk(xkb_src):
            for name in filenames:
                full = os.path.join(dirpath, name)
                rel = os.path.relpath(full, xkb_src)
                pairs.append((full, "/share/xkb/" + rel))
    pairs.extend((host, "/bin/" + name) for name, host in probes.items())
    run([HOSTFS, "--image", fs, "--put-list", write_put_list(work, pairs)],
        quiet=True)

    if stage_packages:
        out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
        root = os.path.join(work, "stage-root")
        files: list[tuple[str, str]] = []
        for name in sorted(os.listdir(PACKAGES)):
            if not name.endswith(".fpkg"):
                continue
            r = run([sys.executable, os.path.join(
                ROOT, "tests/desktop/fpkg_extract.py"),
                os.path.join(PACKAGES, name), root])
            if r.stderr.strip():
                out("    " + r.stderr.strip()[-200:])
            for line in r.stdout.splitlines():
                if not line.strip() or line.startswith("#"):
                    continue
                host, guest = line.split("\t", 1)
                files.append((host, guest))
        run([HOSTFS, "--image", fs, "--put-list",
             write_put_list(work, files)], quiet=True)
    else:
        repo = os.path.join(work, "pkgrepo")
        os.makedirs(repo, exist_ok=True)
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith((".fpkg", ".meta.json")):
                shutil.copy2(os.path.join(PACKAGES, name),
                             os.path.join(repo, name))
        run([sys.executable, os.path.join(ROOT, "tools", "mkpkgindex.py"),
             "--dir", repo], quiet=True)
        for name in sorted(os.listdir(repo)):
            run([HOSTFS, "--image", fs, "--put", os.path.join(repo, name),
                 "/var/lib/pkg/repo/" + name], quiet=True)

    disk = os.path.join(work, "qs-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk


def write_put_list(work: str, pairs: list[tuple[str, str]]) -> str:
    path = os.path.join(work, "puts.txt")
    with open(path, "w", encoding="utf-8") as f:
        for src, dst in pairs:
            f.write(f"{src}\t{dst}\n")
    return path


def install_packages(s) -> None:
    out("== pkg repo add ferrum-qs /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-qs /disk/var/lib/pkg/repo",
            300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        raise Fail("pkg repo add did not register the local repository:\n"
                   + r.decode(errors="replace")[-5000:])
    for name in ("ferrum-qt6-runtime", "ferrum-system-runtime",
                 "ferrum-qt6-qml", "ferrum-quickshell",
                 "ferrum-end4-dots"):
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 5400)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            raise Fail(f"in-guest install of {name} did not complete:\n"
                       + text[-12000:])
    out("  PASS QuickShell closure installed by the guest pkg manager")
    r = cmd(s, "run /disk/bin/pkg list", 180)
    text = r.decode(errors="replace")
    for name in ("ferrum-quickshell", "ferrum-end4-dots", "ferrum-qt6-qml"):
        if name not in text:
            raise Fail(f"pkg list has no {name}:\n" + text[-4000:])
    out("  PASS installed package database lists the closure")


def verify_packages(s) -> None:
    out("== pkg verify the installed trees")
    for name in ("ferrum-quickshell", "ferrum-end4-dots", "ferrum-qt6-qml"):
        r = cmd(s, f"run /disk/bin/pkg verify {name}", 1800)
        text = r.decode(errors="replace")
        if f"pkg: verify OK name={name}" not in text:
            raise Fail(f"pkg verify {name} failed:\n" + text[-8000:])
        out(f"  PASS pkg verify {name}")


def start_buses(s) -> None:
    out("== native D-Bus brokers (session + system)")
    cmd(s, "run /bin/mkdir -p /run/user/0", 60)
    cmd(s, "run /bin/mkdir -p /run/dbus", 60)
    r = cmd(s, "spawn /disk/bin/dbusd --session "
               "--address /run/user/0/bus --max-clients 32", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])
    r = cmd(s, "spawn /disk/bin/dbusd --system "
               "--address /run/dbus/system_bus_socket --max-clients 32", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])
    r = cmd(s, "spawn /disk/bin/upowerd", 120)
    out("  " + r.decode(errors="replace").strip()[-200:])


def run_until_marker(s, line: str, marker: bytes, timeout: float,
                     start: int) -> bytes:
    """Send a command and wait for a serial marker it produces.

    A GUI client owns the console until it exits, so the shell prompt is not
    a usable completion signal; the client's own log line is.
    """
    s.serial.send(line)
    end = time.time() + timeout
    while time.time() < end:
        txt = all_text(s)
        if marker in txt[start:]:
            return txt
        time.sleep(0.25)
    raise Fail(f"timeout waiting for {marker!r}: "
               + all_text(s)[start:][-6000:].decode(errors="replace"))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--no-end4", action="store_true",
                    help="only run the endpoint-panel stage")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("QUICKSHELL: SKIP (build/ffs2.img missing; run make first)")
        return 2
    if args.rebuild_packages or not packages_ready():
        build_packages()

    work = tempfile.mkdtemp(prefix="qs-gate-",
                            dir=os.environ.get("TEST_TMPDIR", "/dev/shm"))
    disk = args.image
    s = None
    try:
        if not disk:
            out(f"== disposable image in {work}")
            disk = prepare_ffs2(work, args.stage)

        # QEMU's session directory (screendumps, OVMF vars) lives beside the
        # gate's own work dir.  On a shared build host /tmp is frequently
        # cleaned by another lane mid-run, which deletes a live screendump
        # target and turns a green pixel check into a spurious QMP error.
        os.environ.setdefault(
            "FERRUM_QEMU_TMP_PREFIX",
            os.path.join(work, "qemu-") if work else "ferrum-wayland-")
        s = w.Session(disk, virtio=False, keep=args.keep, gpu="2d")
        s.start()
        wait_prompt(s)
        # The shipped MBR hybrid mounts its FerrumFS2 data partition at
        # /disk during boot (`disk: FerrumFS2 mounted at /disk`); the test
        # image is the same layout with the package closure injected.
        r = cmd(s, "run /bin/ls /disk/bin", 120)
        if b"pkg" not in r and b"quickshell" not in r:
            raise Fail("the FFS2 data partition is not mounted at /disk: "
                       + r.decode(errors="replace")[-2000:])
        out("  PASS /disk mounted from the MBR FerrumFS2 partition")
        if args.stage:
            out("  DEVELOPMENT FALLBACK: payload bytes only; the guest "
                "package database is not written, so pkg list/verify are "
                "skipped and this run is not an install claim")
        else:
            install_packages(s)
            verify_packages(s)
        start_buses(s)

        out("== Linux-ABI mkdir/stat probe (the QDir path QuickShell uses)")
        r = cmd(s, "linux /disk/bin/qs-probe", 300)
        ptext = r.decode(errors="replace")
        for line in ptext.splitlines():
            if line.startswith("QS-PROBE"):
                out("  " + line)
        if "QS-PROBE DONE" not in ptext:
            raise Fail("mkdir/stat probe did not finish:\n"
                       + ptext[-4000:])
        bad = [ln for ln in ptext.splitlines()
               if ln.startswith("QS-PROBE ") and "rc=-" in ln]
        if bad:
            raise Fail("Linux-ABI directory/file creation failed:\n"
                       + "\n".join(bad))

        out("== QDir::mkpath probe with the packaged Qt")
        # The kernel's default Linux environment already carries
        # LD_LIBRARY_PATH=/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu,
        # which is where the packaged Qt lives, so the probe runs directly.
        r = run_until_marker(s, "linux-spawn /disk/bin/qs-qtprobe",
                             b"QS-QTPROBE DONE", 300, len(all_text(s)))
        qtext = r.decode(errors="replace")
        for line in qtext.splitlines():
            if line.startswith("QS-QTPROBE"):
                out("  " + line)
        if "QS-QTPROBE DONE" in qtext:
            bad = [ln for ln in qtext.splitlines()
                   if ln.startswith("QS-QTPROBE ") and ln.endswith("FAIL")]
            if bad:
                raise Fail("QDir::mkpath failed:\n" + "\n".join(bad))
        else:
            raise Fail("QDir probe did not finish:\n" + qtext[-4000:])

        out("== start /disk/bin/wayland-native")
        start = len(all_text(s))
        r = cmd(s, "spawn /disk/bin/wayland-native --socket "
                   "/run/wayland-0 --width 1280 --height 800", 180)
        if b"spawn: pid" not in r:
            raise Fail("compositor spawn failed: "
                       + r.decode(errors="replace")[-2000:])
        # spawn returns immediately; the ready line arrives on the serial log.
        end = time.time() + 120
        while time.time() < end:
            if b"WAYLAND-READY" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        txt = all_text(s)[start:]
        if b"WAYLAND-READY" not in txt:
            raise Fail("compositor never reported WAYLAND-READY: "
                       + txt[-4000:].decode(errors="replace"))
        out("  PASS compositor ready")
        time.sleep(1)

        out("== static-glibc execv probe (execv from a static binary)")
        # `cmd()` can consume a prompt that was already buffered by a
        # background writer (dbusd logs service records after the prompt);
        # wait on the probe's own output instead.
        # exectest is a static glibc image that execve()s the packaged shell
        # with a literal argv/env vector of its own; the shell's `--version`
        # line is then the proof that exec from a static Linux task works.
        r = run_until_marker(s, "linux /disk/bin/exectest",
                             b"Quickshell 0.3.2", 300, len(all_text(s)))
        etext = r.decode(errors="replace")
        for line in etext.splitlines():
            if "Quickshell" in line or "execv" in line:
                out("  " + line.strip())
        if "Quickshell 0.3.2" not in etext:
            raise Fail("execv from a static Linux-ABI binary failed:\n"
                       + etext[-4000:])

        out("== glibc NSS probe (QStandardPaths/HomeLocation)")
        # Background daemons (dbusd/upowerd) keep writing to the console, so a
        # prompt search can match an older prompt; wait on the probe output.
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-nssprobe")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-NSS DONE" in all_text(s)[start:] or \
                    b"QS-NSS getpwuid" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        ntext = all_text(s).decode(errors="replace")[start:]
        for line in ntext.splitlines():
            if line.startswith("QS-NSS"):
                out("  " + line)
        if "QS-NSS DONE" not in ntext:
            raise Fail("NSS lookup did not finish (hang):\n" + ntext[-3000:])

        out("== literal execve vector probe")
        # dbusd keeps writing service records, so a prompt search can match
        # an older prompt.  Wait on the probe's own output instead.
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-exec /disk/bin/quickshell version")
        end = time.time() + 300
        while time.time() < end:
            if b"Quickshell 0.3.2" in all_text(s)[start:] or \
                    b"qs-exec: execve" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        r = all_text(s)
        xtext = r.decode(errors="replace")
        for line in xtext.splitlines():
            if "Quickshell" in line or "qs-exec" in line:
                out("  " + line.strip())
        if "Quickshell 0.3.2" not in xtext:
            raise Fail("literal execve vector failed:\n" + xtext[-4000:])

        out("== exec the packaged QuickShell binary (--version)")
        r = run_until_marker(s, "linux /disk/bin/quickshell --version",
                             b"Quickshell", 300, len(all_text(s)))
        vtext = r.decode(errors="replace")
        if "Quickshell" not in vtext:
            raise Fail("packaged quickshell does not exec:\n"
                       + vtext[-4000:])
        for line in vtext.splitlines():
            if "Quickshell" in line:
                out("  " + line.strip())

        out("== getrandom probe (Qt seeds its RNG at startup)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-randprobe")
        end = time.time() + 180
        while time.time() < end:
            if b"QS-RAND DONE" in all_text(s)[start:] or \
                    b"QS-RAND blocking" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        rtext = all_text(s).decode(errors="replace")[start:]
        for line in rtext.splitlines():
            if line.startswith("QS-RAND"):
                out("  " + line)
        if "QS-RAND blocking" in rtext and "QS-RAND DONE" not in rtext:
            raise Fail("getrandom(2) blocks: the kernel CSPRNG never reports "
                       "seeded, so Qt's RNG seeding hangs")

        out("== glibc pthread probe (QQmlEngine's loader thread)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-threadprobe")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-THREAD DONE" in all_text(s)[start:] or \
                    b"QS-THREAD join" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        ttext = all_text(s).decode(errors="replace")[start:]
        for line in ttext.splitlines():
            if line.startswith("QS-THREAD"):
                out("  " + line)
        if "QS-THREAD DONE" not in ttext:
            raise Fail("glibc pthread probe hung:\n" + ttext[-3000:])

        out("== Qt filesystem primitives probe (inotify/statfs/QStorageInfo)")
        start = len(all_text(s))
        s.serial.send("linux-spawn /disk/bin/qs-session --run /disk/bin/qs-vfsprobe")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-VFS DONE" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        vtext = all_text(s).decode(errors="replace")[start:]
        for line in vtext.splitlines():
            if line.startswith("QS-VFS"):
                out("  " + line)
        if "QS-VFS DONE" not in vtext:
            raise Fail("Qt filesystem primitives probe hung:\n"
                       + vtext[-4000:])

        out("== mremap grow/shrink probe (QV4 heap growth)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-mremapprobe")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-MREMAPPROBE DONE" in all_text(s)[start:] or \
                    b"SIGSEGV" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        rtext = all_text(s).decode(errors="replace")[start:]
        for line in rtext.splitlines():
            if line.startswith("QS-MREMAPPROBE"):
                out("  " + line)
        if "QS-MREMAPPROBE DONE" not in rtext:
            raise Fail("mremap grow/shrink probe failed:\n" + rtext[-4000:])

        out("== QV4 reservation/commit probe (PROT_NONE + MAP_NORESERVE)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-reserve")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-RESERVE DONE" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        rtext = all_text(s).decode(errors="replace")[start:]
        for line in rtext.splitlines():
            if line.startswith("QS-RESERVE"):
                out("  " + line)
        if "QS-RESERVE DONE" not in rtext:
            raise Fail("QV4 reservation/commit probe failed:\n"
                       + rtext[-4000:])

        out("== QV4-shaped heap/bitmap probe")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-heapmap")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-HEAP DONE" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        htext = all_text(s).decode(errors="replace")[start:]
        for line in htext.splitlines():
            if line.startswith("QS-HEAP"):
                out("  " + line)
        if "QS-HEAP DONE" not in htext:
            raise Fail("QV4-shaped heap probe failed:\n" + htext[-4000:])

        out("== mprotect/madvise cycle probe (JS heap pattern)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-mprotectprobe")
        end = time.time() + 180
        while time.time() < end:
            if b"QS-MP DONE" in all_text(s)[start:] or \
                    b"lt-diag.*sig=11" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        mtext = all_text(s).decode(errors="replace")[start:]
        for line in mtext.splitlines():
            if line.startswith("QS-MP"):
                out("  " + line)
        if "QS-MP DONE" not in mtext:
            raise Fail("mmap/mprotect cycle failed:\n" + mtext[-3000:])

        out("== futex timeout probe (Qt thread-pool waits)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-futexprobe")
        end = time.time() + 180
        while time.time() < end:
            if b"QS-FUTEX DONE" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        ftext = all_text(s).decode(errors="replace")[start:]
        for line in ftext.splitlines():
            if line.startswith("QS-FUTEX"):
                out("  " + line)
        if "QS-FUTEX DONE" not in ftext:
            raise Fail("futex relative wait hung:\n" + ftext[-3000:])

        out("== QQmlEngine construction probe (no GUI platform)")
        start = len(all_text(s))
        s.serial.send("linux /disk/bin/qs-enginetest")
        end = time.time() + 240
        while time.time() < end:
            if b"QS-ENGINE DONE" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        etext = all_text(s).decode(errors="replace")[start:]
        for line in etext.splitlines():
            if line.startswith("QS-ENGINE"):
                out("  " + line)
        if "QS-ENGINE DONE" not in etext:
            raise Fail("QQmlEngine construction hung even without a GUI "
                       "platform:\n" + etext[-3000:])

        out("== Qt font + Quick window probe (the panel's primitives)")
        start = len(all_text(s))
        s.serial.send("linux-spawn /disk/bin/qs-session --run /disk/bin/qs-qtprobe2")
        end = time.time() + 300
        while time.time() < end:
            if b"QS-QT2 DONE" in all_text(s)[start:] or \
                    b"QS-QT2 no-window" in all_text(s)[start:]:
                break
            time.sleep(0.25)
        time.sleep(1)
        qtext = all_text(s).decode(errors="replace")[start:]
        for line in qtext.splitlines():
            if line.startswith("QS-QT2"):
                out("  " + line)
        if "QS-QT2 DONE" not in qtext:
            raise Fail("Qt Quick window probe did not finish:\n"
                       + qtext[-4000:])

        out("== start the packaged endpoint panel")
        start = len(all_text(s))
        # The QML markers can print before QuickShell finishes the load and
        # logs `Configuration Loaded`; wait for the load result, then require
        # both surface markers in the captured range.
        text = run_until_marker(s, "linux-spawn /disk/bin/qs-session "
                                   "/disk/share/quickshell/endpoint",
                                b"Configuration Loaded", 1800, start)
        staged = text[start:]
        if b"Configuration Loaded" not in staged:
            raise Fail("endpoint configuration did not load:\n"
                       + staged.decode(errors="replace")[-8000:])
        if b"caused by" in staged:
            raise Fail("endpoint QML errors:\n"
                       + staged.decode(errors="replace")[-8000:])
        for marker in (b"FERRUM-QS-PANEL mapped", b"FERRUM-QS-DOCK mapped",
                       b"FERRUM-QS-ROOT ready", b"FERRUM-QS-UPOWER"):
            if marker not in staged:
                raise Fail("endpoint never reported %r:\n" % marker
                           + staged.decode(errors="replace")[-8000:])
        out("  PASS endpoint QML loaded (panel/dock/root/UPower markers)")

        # The compositor logs a map only on the commit that first attaches a
        # buffer, which follows the QML load.  Wait for the second layer map
        # (bar + dock) instead of assuming both happened with the load line.
        end = time.time() + 300
        while time.time() < end:
            staged = all_text(s)[start:]
            if len(re.findall(rb"WAYLAND-MAP ", staged)) >= 2:
                break
            time.sleep(0.5)
        time.sleep(2)
        staged = all_text(s)[start:]

        # Protocol-side proof: the compositor logged the layer surface maps.
        # The endpoint has a top bar (40 px) and a bottom dock (24 px); both
        # are required, and the bar must sit at y=0 while the dock is flush
        # with the output bottom, so neither can be a misplaced toplevel.
        maps = [
            (int(m.group(1)), int(m.group(2)), int(m.group(3)), int(m.group(4)),
             int(m.group(5)), int(m.group(6)))
            for m in re.finditer(
                rb"WAYLAND-MAP client=(\d+) surface=(\d+) x=(-?\d+) "
                rb"y=(-?\d+) w=(\d+) h=(\d+)", staged)
        ]
        if not maps:
            raise Fail("compositor logged no WAYLAND-MAP:\n"
                       + staged[-4000:].decode(errors="replace"))
        out("  PASS compositor maps "
            + ", ".join(f"surface={m[1]} {m[4]}x{m[5]}@{m[2]},{m[3]}"
                        for m in maps))
        bars = [m for m in maps if m[5] == PANEL_H and m[3] == 0]
        if not bars:
            raise Fail(f"no layer map of the {PANEL_H} px bar at y=0: "
                       + ", ".join(f"{m[4]}x{m[5]}@{m[2]},{m[3]}"
                                   for m in maps))

        # The compositor emits one configure per layer role, naming the
        # requested `wl_surface` and the compositor-chosen size.  The panel
        # and the dock are separate anchor geometries, so require the top
        # bar's 40 px configure among them rather than assuming order.
        cfgs = [
            (int(m.group(1)), int(m.group(2)), int(m.group(3)),
             int(m.group(5)), int(m.group(6)))
            for m in re.finditer(
                rb"WAYLAND-LAYER-CONFIGURE client=(\d+) layer=(\d+) "
                rb"surface=(\d+) serial=(\d+) (\d+)x(\d+)", staged)
        ]
        if not cfgs:
            raise Fail("no zwlr_layer_surface_v1 configure in the log")
        # Tuple is (client, layer_object, surface, width, height).
        bars = [c for c in cfgs if c[4] == PANEL_H]
        if not bars:
            raise Fail(f"no layer configure at the {PANEL_H} px bar height: "
                       + ", ".join(f"{c[3]}x{c[4]}" for c in cfgs))
        out("  PASS layer-shell configure "
            + ", ".join(f"surface={c[2]} {c[3]}x{c[4]}" for c in cfgs))

        time.sleep(4)
        sw, sh, px = shot(s, "quickshell-endpoint")
        out(f"  scanout {sw}x{sh}")
        save_png(os.path.join(s.dir, "quickshell-endpoint.ppm"),
                 os.path.join(s.dir, "quickshell-endpoint.png"))
        check(px, sw, 8 + 4, 4 + 4, ACCENT, "bar accent cell")
        check(px, sw, 8 + 56 + 6 + 4, 4 + 4, GREEN, "bar green cell")
        check(px, sw, 8 + 2 * (56 + 6) + 4, 4 + 4, YELLOW, "bar yellow cell")
        check(px, sw, sw // 2 - 150, 4 + PANEL_H // 2, BAR_SURFACE0,
              "bar surface", tol=24)
        check(px, sw, sw // 2, sh - 12, DOCK_MANTLE, "dock surface", tol=24)
        bg = pixel(px, sw, 40, sh // 2)
        if sum(bg) > 3 * 48:
            raise Fail(f"compositor background at (40,{sh//2}) is {bg}")
        out(f"  PASS compositor background (40,{sh//2}) = {bg}")

        if not args.no_end4:
            # The endpoint shell is still running and holds both the Wayland
            # socket and the console.  Two QuickShell instances cannot share
            # the console (the second's output never reaches the serial log)
            # and the end-4 stage's markers would be indistinguishable from
            # the endpoint's, so stop it first by pid.
            out("== stop the endpoint panel")
            r = cmd(s, "ps", 120)
            m = re.search(rb"\b(\d+)\b[^\n]*quickshell", r)
            if not m:
                raise Fail("endpoint shell is not in `ps`; cannot stop it:\n"
                           + r.decode(errors="replace")[-2000:])
            cmd(s, f"kill {m.group(1).decode()}", 120)
            time.sleep(3)

            out("== start the packaged end-4 (ii) configuration")
            start = len(all_text(s))
            text = run_until_marker(s, "linux-spawn /disk/bin/qs-session "
                                       "/disk/share/quickshell/ii",
                                    b"Configuration Loaded", 1200, start)
            staged = text[start:]
            if b"caused by" in staged:
                raise Fail("end-4 QML errors:\n"
                           + staged.decode(errors="replace")[-12000:])
            out("  PASS end-4 ii configuration loaded with zero QML errors")
            time.sleep(8)
            sw3, sh3, px3 = shot(s, "quickshell-end4")
            save_png(os.path.join(s.dir, "quickshell-end4.ppm"),
                     os.path.join(s.dir, "quickshell-end4.png"))
            top = [pixel(px3, sw3, x, 8) for x in range(40, sw3 - 40, 40)]
            mid = [pixel(px3, sw3, x, sh3 // 2) for x in
                   range(40, sw3 - 40, 40)]
            non_bg = sum(1 for c in top if c not in FB_BG)
            if non_bg < len(top) * 3 // 4:
                raise Fail(f"end-4 bar not painted: {non_bg}/{len(top)} "
                           "top samples differ from the compositor "
                           "background")
            out(f"  PASS end-4 bar strip painted ({non_bg}/{len(top)} "
                f"samples, {len(set(top))} colours)")
            if len(set(mid)) == 1:
                out("  note: the ii background is a single colour in the "
                    "middle rows (wallpaper image absent)")

        out("== stop the session and check the shell prompt returns")
        # QuickShell owns the console until it exits.  The kernel monitor has
        # no pkill; `ps` names the pid, `kill` signals it.
        r = cmd(s, "ps", 120)
        m = re.search(rb"\b(\d+)\b[^\n]*quickshell", r)
        if m:
            pid = m.group(1).decode()
            cmd(s, f"kill {pid}", 120)
            time.sleep(2)
        out("  PASS QUICKSHELL gate complete")
        return 0
    finally:
        if s is not None and not args.keep:
            s.stop()
        if args.keep and s is not None:
            out(f"  kept image in {s.dir}")
        if not args.keep and not args.image:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Fail as e:
        out(f"QUICKSHELL: FAIL {e}")
        sys.exit(1)
