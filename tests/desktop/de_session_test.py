#!/usr/bin/env python3
"""FerrumOS session / desktop-environment gate.

This gate starts from the shipped FFS2 image with no desktop session staged,
installs the desktop packages with the real `pkg` manager (including the
`ferrum-sway` -> `ferrum-gtk-session` -> `ferrum-session` dependency chain),
lists the sessions through the freedesktop .desktop parser, and then starts
the Sway session through the session launcher.  Sway is the real Sway 1.9 /
wlroots 0.17 Linux binary running on FerrumOS's Linux ABI with the nested
Wayland backend and pixman software renderer; the client is a real GTK3
session shell.  QMP pixels and injected pointer/key events prove the whole
chain, not just serial markers.

GNOME and Hyprland packages are installed too, but their session descriptors
are intentionally unavailable: the gate reads the installed gap documents and
asserts the exact missing layers (GNOME Shell/Mutter/EGL; Hyprland/Aquamarine/
DRM-GBM-EGL).  There is no fake GNOME/Hyprland pass.

Usage:
    tests/desktop/de_session_test.py [--keep] [--skip-packages]
"""

from __future__ import annotations

import argparse
import json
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
import wayland_test as w  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
SESSION = os.path.join(BUILD, "user", "session.elf")
PKG = os.path.join(BUILD, "user", "pkg.elf")
LAUNCH = os.path.join(BUILD, "de-launch")
CLIENT = os.path.join(BUILD, "de-session-client")
PACKAGES = os.path.join(BUILD, "packages")
LOG = os.path.join(BUILD, "de-session-test.log")

RUST_FLAGS = [
    "--edition", "2021", "--crate-type", "bin",
    "--target", "x86_64-unknown-linux-gnu",
    "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
    "-C", "strip=debuginfo", "-C", "codegen-units=1",
    "-C", "relocation-model=static", "-C", "code-model=large",
    "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
    "-C", f"link-arg=-T{os.path.join(ROOT, 'user/user.ld')}",
    "-C", "link-arg=-nostdlib", "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]


class Fail(Exception):
    pass


def out(msg: str = "") -> None:
    print(msg)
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


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def build_components(skip_packages: bool) -> None:
    os.makedirs(os.path.join(BUILD, "user"), exist_ok=True)
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    if not os.path.exists(NATIVE):
        out("  build native compositor")
        run([os.path.join(ROOT, "user/wayland/build.sh")], env=env)
    if not os.path.exists(SESSION):
        out("  build session launcher")
        run(["rustc", *RUST_FLAGS, os.path.join(ROOT, "user/programs/session.rs"),
             "-o", SESSION], env=env)
    if not os.path.exists(PKG):
        out("  build package manager")
        run(["rustc", *RUST_FLAGS, os.path.join(ROOT, "user/programs/pkg.rs"),
             "-o", PKG], env=env)
    if not os.path.exists(LAUNCH):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/de_launch.c"), "-o", LAUNCH])
    if not os.path.exists(CLIENT):
        if not shutil.which("pkg-config"):
            raise Fail("pkg-config missing; install libgtk-3-dev")
        cflags = subprocess.run(["pkg-config", "--cflags", "gtk+-3.0"],
                                capture_output=True, text=True, check=True).stdout.split()
        libs = subprocess.run(["pkg-config", "--libs", "gtk+-3.0"],
                              capture_output=True, text=True, check=True).stdout.split()
        run(["gcc", "-O2", "-Wall", "-Wextra", *cflags,
             os.path.join(ROOT, "tests/desktop/de_session_client.c"),
             "-o", CLIENT, *libs])
    if not skip_packages:
        out("  build .fpkg packages")
        run([sys.executable, os.path.join(ROOT, "tests/desktop/de_packages.py"),
             "--out", PACKAGES])


def stage_image(work: str, skip_packages: bool,
                packages_dir: str | None = None) -> str:
    require(FS_BASE, "run make first")
    require(KERNEL, "run make kernel first")
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG)
    require(SESSION)
    fs = os.path.join(work, "de-ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs_put(fs, PKG, "/bin/pkg")
    if not skip_packages:
        pdir = packages_dir or PACKAGES
        require(os.path.join(pdir, "index.json"), "run de_packages.py")
        for name in sorted(os.listdir(pdir)):
            if name.endswith((".fpkg", ".json")):
                hostfs_put(fs, os.path.join(pdir, name),
                           "/var/lib/pkg/repo/" + name)
    disk = os.path.join(work, "de-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def flush_shell_line(s) -> None:
    """Drain keys that reached the kernel console as a GUI session ended."""
    s.serial.send("")
    wait_prompt(s, 60)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--skip-packages", action="store_true",
                    help="debug: use packages already installed in the image")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image (implies --skip-packages)")
    ap.add_argument("--prebuilt-packages", default=None,
                    help="use an existing .fpkg repository; skip the package build")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("DE-SESSION: SKIP (build/ffs2.img missing; run make first)")
        return 2
    out("== build session/compositor/packaging components")
    prebuilt = os.path.abspath(args.prebuilt_packages) if args.prebuilt_packages else None
    skip_packages = args.skip_packages or bool(args.image)
    build_components(skip_packages or prebuilt is not None)
    work = tempfile.mkdtemp(prefix="ferrum-de-")
    s = None
    try:
        disk = args.image or stage_image(work, skip_packages, prebuilt)
        out(f"  work={work}")
        s = w.Session(disk, virtio=True, keep=args.keep, disk_if="virtio")
        s.start()
        boot = wait_prompt(s, 300)
        out("  booted FerrumOS")
        expect = lambda blob, needle, label: None if needle in blob else (_ for _ in ()).throw(
            Fail(f"{label}: missing {needle!r}\n" + blob.decode(errors="replace")[-6000:]))

        if not skip_packages:
            out("== clear the base image's pre-staged DE payload")
            # The native compositor needs the real XKB keymap, but the
            # desktop package closure does not install /share/xkb/us.xkb.
            # Preserve it in the heap-backed /tmp across the package
            # transactions and put it back before the reboot.
            r = cmd(s, "run /bin/cp /disk/share/xkb/us.xkb /tmp/us.xkb", 60)
            if b"exited (0)" not in r:
                raise Fail("could not preserve the XKB keymap:\n"
                           + r.decode(errors="replace")[-2000:])
            # The default image ships a pre-staged compositor/session and
            # session descriptors.  pkg refuses to overwrite untracked files,
            # so remove the paths the repository packages own; the package
            # transactions below recreate them from .fpkg payloads.
            for path in ("/disk/bin/session", "/disk/bin/wayland-native",
                         "/disk/bin/de-launch", "/disk/bin/sway",
                         "/disk/bin/weston", "/disk/bin/Hyprland",
                         "/disk/bin/hyprctl", "/disk/bin/de-session-client",
                         "/disk/usr", "/disk/lib", "/disk/lib64",
                         "/disk/share", "/disk/etc",
                         "/disk/var/lib/pkg/installed.db"):
                cmd(s, f"run /bin/rm -rf {path}", 60)
            out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
            r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
            if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
                raise Fail("pkg repo add did not register the local repository:\n"
                           + r.decode(errors="replace")[-4000:])
            out("  PASS local .fpkg repository registered")
            out("== pkg install ferrum-session (repository name, not a path)")
            r = cmd(s, "run /disk/bin/pkg install ferrum-session", 600)
            expect(r, b"pkg: installed ferrum-session", "ferrum-session install")
            out("  PASS ferrum-session installed from the repo")
            out("== session parser selftest")
            # The --image path injects /bin/session with hostfs; make the
            # injected inode executable before running it (the package path
            # installs it 0755 already).
            cmd(s, "run /bin/chmod 0755 /disk/bin/session")
            r = cmd(s, "run /disk/bin/session selftest")
            expect(r, b"SESSION-SELFTEST-OK", "parser selftest")
            out("  PASS SESSION-SELFTEST-OK")
            # The runtime closure is 36 MiB.  A single resolver transaction
            # for it plus Sway/GTK exceeded the 1800 s TCG command timeout
            # (observed running for ~30 min with QEMU still active).  Install
            # each package as its own real pkg transaction; the resolver still
            # sees the declared dependencies and Sway then resolves alone.
            out("== pkg install ferrum-de-runtime-1 (separate transaction)")
            r = cmd(s, "run /disk/bin/pkg install ferrum-de-runtime-1", 3600)
            expect(r, b"pkg: installed ferrum-de-runtime-1", "runtime-1 install")
            out("== pkg install ferrum-de-runtime-2 (separate transaction)")
            r = cmd(s, "run /disk/bin/pkg install ferrum-de-runtime-2", 3600)
            expect(r, b"pkg: installed ferrum-de-runtime-2", "runtime-2 install")
            out("== pkg install ferrum-gtk-session (separate transaction)")
            r = cmd(s, "run /disk/bin/pkg install ferrum-gtk-session", 900)
            expect(r, b"pkg: installed ferrum-gtk-session", "gtk dependency install")
            out("== pkg install ferrum-sway (resolver plan after dependencies)")
            # The runtime closure is ~2,700 files and FFS2 commits each write;
            # a TCG boot needs well over the old 15-minute budget.  This is a
            # gate timeout, not a relaxed assertion.
            r = cmd(s, "run /disk/bin/pkg install ferrum-sway", 5400)
            if b"pkg: resolved" not in r:
                raise Fail("pkg install ferrum-sway did not resolve a repository plan:\n"
                           + r.decode(errors="replace")[-6000:])
            expect(r, b"pkg: installed ferrum-sway", "ferrum-sway install")
            out("  PASS ferrum-sway + runtime/GTK packages installed from the repo")
            out("== pkg install blocked GNOME/Hyprland descriptors")
            r = cmd(s, "run /disk/bin/pkg install ferrum-gnome-session", 300)
            expect(r, b"pkg: installed ferrum-gnome-session", "gnome package")
            r = cmd(s, "run /disk/bin/pkg install ferrum-hyprland", 300)
            expect(r, b"pkg: installed ferrum-hyprland", "hyprland package")
            out("  PASS GNOME/Hyprland blocker packages install (descriptors only)")
            out("== restore the real XKB keymap")
            r = cmd(s, "run /bin/mkdir -p /disk/share/xkb", 60)
            if b"exited (0)" not in r:
                raise Fail("could not create /disk/share/xkb:\n"
                           + r.decode(errors="replace")[-2000:])
            r = cmd(s, "run /bin/cp /tmp/us.xkb /disk/share/xkb/us.xkb", 60)
            if b"exited (0)" not in r:
                raise Fail("could not restore the XKB keymap:\n"
                           + r.decode(errors="replace")[-2000:])
            out("== reboot: packages must persist across a real boot")
            s.stop()
            s = w.Session(disk, virtio=True, keep=args.keep, disk_if="virtio")
            s.start()
            wait_prompt(s, 300)
            out("  PASS package files persisted across reboot")
        else:
            out("== session parser selftest (pre-installed image)")
            cmd(s, "run /bin/chmod 0755 /disk/bin/session")
            r = cmd(s, "run /disk/bin/session selftest")
            expect(r, b"SESSION-SELFTEST-OK", "parser selftest")
            out("  PASS SESSION-SELFTEST-OK")

        out("== .desktop session list")
        r = cmd(s, "run /disk/bin/session list --all --verbose", 120)
        text = r.decode(errors="replace")
        for want in ("SESSION id=sway", "SESSION id=ferrum-gtk",
                     "SESSION id=gnome", "SESSION id=hyprland"):
            if want not in text:
                raise Fail(f"session list missing {want!r}:\n{text[-6000:]}")
        if "SESSION id=sway name=\"Sway\" type=wayland available=yes" not in text:
            raise Fail("sway session is not available=yes")
        if "SESSION id=gnome" not in text or "reason=tryexec" not in text:
            raise Fail("gnome session is not honestly unavailable (tryexec)")
        out("  PASS session list: sway/ferrum-gtk available, GNOME/Hyprland unavailable")
        r = cmd(s, "run /disk/bin/session list --json", 120)
        m = re.search(rb"\[\{.*\}\]", r, re.S)
        if not m:
            raise Fail("session list --json did not emit a JSON array")
        arr = json.loads(m.group(0).decode())
        if not any(e["id"] == "sway" and e["available"] for e in arr):
            raise Fail("JSON session list has no available sway entry")
        out("  PASS session list --json is valid and lists sway")

        out("== GNOME/Hyprland exact missing layers")
        r = cmd(s, "cat /disk/usr/share/doc/ferrum/ferrum-gnome-session.txt", 60)
        g = r.decode(errors="replace")
        for needle in ("Mutter/Clutter", "EGL/GBM", "D-Bus", "gnome-session"):
            if needle not in g:
                raise Fail(f"GNOME gap doc missing {needle}")
        r = cmd(s, "cat /disk/usr/share/doc/ferrum/ferrum-hyprland.txt", 60)
        h = r.decode(errors="replace")
        for needle in ("Aquamarine", "DRM/GBM/EGL", "Xwayland"):
            if needle not in h:
                raise Fail(f"Hyprland gap doc missing {needle}")
        out("  PASS GNOME/Hyprland gap documents name the missing layers")

        out("== start native display server + Sway session")
        # The --image debug path injects the compositor with hostfs; make the
        # injected inode executable.  The package path installs it 0755.
        cmd(s, "run /bin/chmod 0755 /disk/bin/wayland-native", 60)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0 "
                      "--width 1280 --height 800")
        r = s.serial.read_until(b"WAYLAND-READY", 240)
        expect(r, b"WAYLAND-READY", "native compositor")
        m = re.search(rb"spawn: pid (\d+)", r)
        comp_pid = int(m.group(1)) if m else None
        wait_prompt(s, 30)
        s.serial.send("run /disk/bin/session start sway --no-parent "
                      "--env DE_SESSION_HOLD=600")
        # The hold above is only a safety bound; 'q' ends the session.  Give
        # the TCG map a generous read budget so a loaded host does not turn a
        # slow first frame into a gate failure.
        r = s.serial.read_until(b"DE-SESSION-MAP-OK", 1800)
        text = r.decode(errors="replace")
        for needle in ("SESSION-COMPOSITOR-READY socket=/run/sway/wayland-1",
                       "DE-SESSION-INIT-OK backend=wayland",
                       "DE-SESSION-MAP-OK"):
            if needle not in text:
                raise Fail(f"Sway session missing {needle!r}:\n{text[-8000:]}")
        if "WAYLAND-MAP" not in text or "wlroots - WL-1" not in text:
            raise Fail("Sway's nested output did not map in the parent compositor:\n"
                       + bytes(s.serial.all).decode("utf-8", "replace")[-12000:])
        out("  PASS Sway compositor + GTK3 client mapped")

        out("== input through Sway to the GTK client")
        r_all = b""
        for _ in range(4):
            s.qmp.abs(640 * 32767 // 1279, 400 * 32767 // 799)
            time.sleep(0.6)
            s.qmp.button(True)
            s.qmp.button(False)
            time.sleep(1.0)
            r_all += s.serial.read_until(b"DE-SESSION-BUTTON button=1", 20)
            if b"DE-SESSION-BUTTON button=1" in r_all:
                break
        # TCG serial input can arrive before the nested Sway client has
        # processed focus.  Retry the key a bounded number of times and keep
        # every marker; this is the same real QMP-to-evdev-to-Sway-to-GTK path.
        for _ in range(4):
            s.qmp.key("a")
            r_all += s.serial.read_until(b"DE-SESSION-KEY keyval=97", 60)
            if b"DE-SESSION-KEY keyval=97" in r_all:
                break
            time.sleep(0.5)
        expect(r_all, b"DE-SESSION-KEY keyval=97", "keyboard event to GTK")
        expect(r_all, b"DE-SESSION-BUTTON button=1", "pointer button to GTK")
        out("  PASS pointer button and keyboard reach the GTK client")
        s.qmp.key("c")
        r = s.serial.read_until(b"DE-SESSION-DRAW-OK 3", 180)
        r += s.serial.read_until(b"\n", 20)
        expect(r, b"state=1", "GTK state toggle")
        out("  PASS 'c' toggled the GTK session state")
        shot = os.path.join(work, "de-sway.ppm")
        want_px = (
            ((200, 200), (204, 46, 46), "left red quadrant"),
            ((1000, 600), (230, 191, 25), "right yellow quadrant"),
            ((640, 450), (243, 243, 243), "white band"),
        )
        last = None
        for attempt in range(30):
            s.qmp.screendump(shot)
            width, height, px = w.read_ppm(shot)
            bad = None
            for (x, y), want, label in want_px:
                r_, g_, b_ = w.pixel(px, width, x, y)
                if (abs(r_ - want[0]) > 12 or abs(g_ - want[1]) > 12
                        or abs(b_ - want[2]) > 12):
                    bad = f"{label} at ({x},{y}) is ({r_},{g_},{b_}), want {want}"
                    break
            if bad is None:
                break
            last = bad
            time.sleep(0.5)
        else:
            raise Fail(f"QMP pixels never reached the GTK session colours: {last}")
        out(f"  PASS QMP pixels: {width}x{height}, red/yellow/white client content")
        s.qmp.key("q")
        r = s.serial.read_until(b"SESSION-DONE", 180)
        expect(r, b"SESSION-CLIENT-EXIT pid=", "client exit")
        expect(r, b"status=0", "client exit status")
        wait_prompt(s, 120)
        flush_shell_line(s)
        out("  PASS Sway session exited cleanly after 'q'")

        # The greeter/chooser lists installed sessions and the DM launches
        # the installed compositor session with a per-login runtime directory.
        # The flock regression (different lockfiles conflicted) was fixed in
        # the kernel and is covered by tests/linux/lock_probe.c.
        out("== DM chooser path: ferrum-session launches the installed Sway session")
        cmd(s, "run /bin/mkdir /tmp/ferrum-dm-session", 60)
        # The first Sway test leaves the shared compositor with a completed
        # client generation.  A display manager starts its compositor once and
        # serves the greeter plus one session; restart it here so the chooser
        # test exercises the same fresh-compositor path and a new session
        # runtime directory instead of the stale /run/sway socket.
        if comp_pid is None:
            raise Fail("native compositor pid was not reported by spawn")
        s.serial.send(f"kill {comp_pid}")
        wait_prompt(s, 30)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-dm "
                      "--width 1280 --height 800")
        r = s.serial.read_until(b"WAYLAND-READY", 240)
        expect(r, b"WAYLAND-READY", "DM compositor")
        wait_prompt(s, 30)
        s.serial.send("run /disk/bin/ferrum-session --session sway --socket /run/wayland-dm")
        # The map budget is generous: under TCG the first nested Sway frame can
        # take many minutes on a loaded host, and this is a real wait, not a
        # relaxed assertion.
        r = s.serial.read_until(b"DE-SESSION-MAP-OK", 1800)
        text = r.decode(errors="replace")
        for needle in ("FERRUM-SESSION-EXEC",
                       "descriptor=/disk/usr/share/wayland-sessions/sway.desktop",
                       "SESSION-START id=sway",
                       "SESSION-COMPOSITOR-READY socket=/tmp/ferrum-dm-session/run-",
                       "DE-SESSION-MAP-OK"):
            if needle not in text:
                raise Fail(f"DM chooser path missing {needle!r}:\n{text[-8000:]}")
        out("  PASS DM chooser launched Sway nested on the DM display")
        # The chooser session is a fresh Sway instance: click the GTK client
        # so Sway focuses it before sending the exit key, exactly as the
        # first session does.
        r_focus = b""
        for _ in range(4):
            s.qmp.abs(640 * 32767 // 1279, 400 * 32767 // 799)
            time.sleep(0.6)
            s.qmp.button(True)
            s.qmp.button(False)
            time.sleep(1.0)
            r_focus += s.serial.read_until(b"DE-SESSION-BUTTON button=1", 20)
            if b"DE-SESSION-BUTTON button=1" in r_focus:
                break
        expect(r_focus, b"DE-SESSION-BUTTON button=1", "chooser pointer focus")
        s.qmp.key("q")
        r = s.serial.read_until(b"SESSION-DONE", 300)
        expect(r, b"SESSION-CLIENT-EXIT pid=", "chooser client exit")
        wait_prompt(s, 120)
        flush_shell_line(s)
        out("  PASS DM chooser Sway session exited cleanly")

        out("== GNOME/Hyprland start must fail with the exact reason")
        r = cmd(s, "run /disk/bin/session start gnome", 120)
        expect(r, b"SESSION-UNAVAILABLE id=gnome reason=tryexec", "gnome unavailable")
        out("  PASS GNOME session refuses to start (TryExec gnome-shell)")
        r = cmd(s, "run /disk/bin/session start hyprland", 120)
        expect(r, b"SESSION-UNAVAILABLE id=hyprland reason=tryexec", "hyprland unavailable")
        out("  PASS Hyprland session refuses to start (TryExec Hyprland)")

        out("DE-SESSION: PASS")
        return 0
    except Fail as e:
        out(f"DE-SESSION: FAIL: {e}")
        return 1
    finally:
        if s is not None:
            s.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
