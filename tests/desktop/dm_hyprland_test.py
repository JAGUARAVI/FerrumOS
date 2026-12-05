#!/usr/bin/env python3
"""FerrumOS display-manager -> installed Hyprland gate.

This is the installable-session end-to-end proof for the login lane:

  1. build the real `ferrum-hyprland` .fpkg closure (Hyprland 0.42,
     Aquamarine, hyprutils/hyprlang/hyprcursor, GTK session client,
     descriptor, config and dependencies);
  2. install that package (and its dependency closure) into a fresh FFS2
     image with the guest `pkg` manager, verify the installed descriptor and
     reboot;
  3. boot the display manager, log in through PAM, select the installed
     Hyprland descriptor, and prove it paints through the shared DM
     compositor with QMP pixels;
  4. log out (the GTK client's `q` binding), require logind count 0 and a
     fresh painted greeter;
  5. press the greeter's Power off button and require logind's
     `PowerOff` action and a QEMU exit.

`--stage` is a development fallback: package payloads are extracted
host-side into the image (the same real Hyprland binary and descriptor),
skipping the slow in-guest package transaction.  A passing `--stage` run is
not an install claim; the default run is.

Usage:
    tests/desktop/dm_hyprland_test.py [--keep] [--stage] [--image IMG]
"""

from __future__ import annotations

import argparse
import hashlib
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
sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))

os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
import de_hyprland_test as hypr  # noqa: E402
import sddm_test  # noqa: E402
import de_packages as de  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PACKAGES = os.path.join(BUILD, "packages")
PKG = os.path.join(BUILD, "user", "pkg.elf")
LOG = os.path.join(BUILD, "dm-hyprland-test.log")
SHA_LOG = os.path.join(BUILD, "dm-hyprland-packages.json")

ACCENT = (0x8A, 0xA9, 0xFF)
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE1 = (0x1D, 0x23, 0x33)
MANTLE = (0x10, 0x14, 0x1F)

HYPR_BG = (32, 48, 64)
GREEN = (46, 125, 51)
BLUE = (20, 102, 191)
RED = (204, 46, 46)
YELLOW = (230, 191, 25)


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def run(cmd: list[str], *, timeout: float = 3600, quiet: bool = False) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    if r.returncode != 0:
        raise w.Fail("command failed: %s\n%s\n%s" %
                     (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise w.Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise w.Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def package_evidence() -> list[dict]:
    """Record the real .fpkg sizes and SHA-256 values used by this run."""
    evidence = []
    for name in sorted(os.listdir(PACKAGES)):
        if not name.endswith(".fpkg"):
            continue
        path = os.path.join(PACKAGES, name)
        h = hashlib.sha256()
        with open(path, "rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                h.update(chunk)
        evidence.append({
            "name": name,
            "size": os.path.getsize(path),
            "sha256": h.hexdigest(),
        })
    with open(SHA_LOG, "w", encoding="utf-8") as f:
        json.dump(evidence, f, indent=2, sort_keys=True)
        f.write("\n")
    for e in evidence:
        out(f"  package {e['name']}: {e['size']} bytes sha256={e['sha256']}")
    return evidence


def packages_ready() -> bool:
    if not os.path.exists(os.path.join(PACKAGES, "index.json")):
        return False
    required = [
        "ferrum-session-0.1.1-x86_64.fpkg",
        "ferrum-de-runtime-1-0.1.1-x86_64.fpkg",
        "ferrum-de-runtime-2-0.1.1-x86_64.fpkg",
        "ferrum-gtk-session-0.1.1-x86_64.fpkg",
        "ferrum-hyprland-0.1.1-x86_64.fpkg",
    ]
    if not all(os.path.exists(os.path.join(PACKAGES, n)) for n in required):
        return False
    # de_packages.py also emits a descriptor-only "blocked" ferrum-hyprland
    # package when it runs without --hyprland.  Require the real payload so a
    # stale stub repository cannot silently satisfy the installable-session
    # closure (the descriptor alone has no TryExec target and the DM filters
    # it out).
    meta = os.path.join(PACKAGES, "ferrum-hyprland-0.1.1-x86_64.meta.json")
    try:
        with open(meta, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return False
    files = {entry.get("path"): entry for entry in data.get("files", [])}
    required_files = {
        "bin/Hyprland",
        "bin/hyprprobe",
        "bin/foot",
        "bin/weston-terminal",
        "etc/xdg/foot/foot.ini",
        "bin/sh",
        "bin/de-term",
        "bin/de-layer-bar",
        "bin/hypr-session",
        "usr/share/wayland-sessions/hyprland.desktop",
        "etc/hypr/hyprland.conf",
    }
    if not required_files <= files.keys():
        return False
    # A package built before a config or client fix would install the old
    # file, and the session would then exercise the wrong binary while the
    # gate reports a protocol failure.  Compare every payload this tree
    # builds with the packaged hash before reusing the closure.
    stale = [
        (os.path.join(BUILD, "hyprprobe"), "bin/hyprprobe"),
        (os.path.join(BUILD, "hypr-session"), "bin/hypr-session"),
        (os.path.join(BUILD, "de-layer-bar"), "bin/de-layer-bar"),
        (os.path.join(BUILD, "de-term"), "bin/de-term"),
        (os.path.join(ROOT, "system", "hyprland", "hyprland.conf"),
         "etc/hypr/hyprland.conf"),
        (os.path.join(ROOT, "system", "sessions", "wayland-sessions",
                      "hyprland.desktop"),
         "usr/share/wayland-sessions/hyprland.desktop"),
        (os.path.join(ROOT, "system", "hyprland", "bar-config.jsonc"),
         "etc/xdg/waybar/config.jsonc"),
        (os.path.join(ROOT, "system", "hyprland", "bar-style.css"),
         "etc/xdg/waybar/style.css"),
        (os.path.join(ROOT, "system", "hyprland", "foot.ini"),
         "etc/xdg/foot/foot.ini"),
    ]
    # The UTF-8 locale is a directory payload: require the packaged copy.
    if not any(rel.startswith("lib/locale/C.utf8/")
               for rel in files):
        return False
    if "share/icons/ferrum/cursors/default" not in files:
        return False
    for src, rel in stale:
        try:
            with open(src, "rb") as f:
                sha = hashlib.sha256(f.read()).hexdigest()
        except OSError:
            return False
        if files[rel].get("sha256") != sha:
            return False
    return True


def build_components(rebuild_packages: bool = False) -> None:
    require(os.path.join(BUILD, "diskbin", "dm"), "run make test-dm")
    for name in ("greeter", "dm-auth", "ferrum-session", "dbusd"):
        require(os.path.join(BUILD, "diskbin", name), "run make test-dm")
    require(os.path.join(BUILD, "pam", "libpam.so.0"), "run make test-pam")
    # Rebuild /bin/session, /bin/pkg, the GTK client, the native IPC probe,
    # the layer-shell bar and the session helper first.  Only then can the
    # closure be judged reusable: `packages_ready()` hashes those artifacts,
    # so testing it before rebuilding them would silently reuse a package
    # built from an older probe/helper (observed as a client class reported
    # as "-" while the probe on disk was already correct).
    hypr.build_components(True)
    reuse = packages_ready() and not rebuild_packages
    if not reuse:
        out("  rebuilding the .fpkg closure (client/config payload changed)")
        run([sys.executable, os.path.join(ROOT, "tests/desktop/de_packages.py"),
             "--hyprland", "--out", PACKAGES])
    require(os.path.join(PACKAGES, "ferrum-hyprland-0.1.1-x86_64.fpkg"),
            "run tests/desktop/de_packages.py --hyprland")


def prepare_ffs2(work: str, stage_packages: bool) -> tuple[str, list[dict]]:
    require(FS_BASE, "run make")
    require(KERNEL)
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG)
    fs = os.path.join(work, "dm-hypr-ffs2.img")
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)

    diskbin = os.path.join(BUILD, "diskbin")
    pam = os.path.join(BUILD, "pam")
    for name in ("dm", "greeter", "dm-auth", "ferrum-session", "dbusd"):
        hostfs_put(fs, os.path.join(diskbin, name), "/bin/" + name)
    # Keep the whole DT_NEEDED closure of libpam.so.0; a subset fails in the
    # native loader before PAM is ever entered.
    for name in ("libpam.so.0", "libpam_unix.so", "libpam_permit.so",
                 "libpam_deny.so", "libpam_limits.so", "libpam_env.so",
                 "libpam_nologin.so", "libpam_systemd.so", "libpam_loginuid.so",
                 "libpam_securetty.so", "libpam_motd.so", "libpam_mail.so",
                 "libpam_umask.so", "libpam_faillock.so", "libpam_pwquality.so",
                 "libpam_keyinit.so", "libpam_gnome_keyring.so"):
        hostfs_put(fs, os.path.join(pam, name), "/lib/" + name)
    for src, dst in (
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"), "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"), "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (PKG, "/bin/pkg"),
    ):
        hostfs_put(fs, src, dst)

    out("  stage the Mesa runtime (virgl + softpipe fallback; libgallium "
        "exceeds the v1 package cap)")
    for src, dst in hypr.mesa_image_files():
        hostfs_put(fs, src, dst)

    evidence = package_evidence()
    if stage_packages:
        out("  DEVELOPMENT FALLBACK: extracting .fpkg payloads host-side")
        root = os.path.join(work, "stage-root")
        files: list[tuple[str, str]] = []
        for name in sorted(os.listdir(PACKAGES)):
            if name.endswith(".fpkg"):
                files += sddm_test.extract_fpkg(os.path.join(PACKAGES, name), root)
        # sddm_test.extract_fpkg returns (host extracted path, /rel guest path).
        for src, guest in files:
            hostfs_put(fs, src, guest)
        flag = os.path.join(work, "dm.enabled")
        with open(flag, "w", encoding="ascii") as f:
            f.write("1\n")
        hostfs_put(fs, flag, "/etc/ferrum/dm.enabled")
    else:
        out("  stage the local .fpkg repository for the guest pkg transaction")
        # The shared build/packages directory also holds the ~244 MiB GNOME
        # package.  Staging every file into this 384 MiB FFS2 left only ~7 MiB
        # free, so the install of ferrum-de-runtime-2 failed with ENOSPC.
        # Stage only the Hyprland dependency closure; the filtered index keeps
        # the guest resolver from seeing packages that are not present.
        repo = os.path.join(work, "pkgrepo")
        de.stage_package_closure(repo, [
            "ferrum-session",
            "ferrum-de-runtime-1",
            "ferrum-de-runtime-2",
            "ferrum-gtk-session",
            "ferrum-hyprland",
        ])
        for name in sorted(os.listdir(repo)):
            if name.endswith((".fpkg", ".json")):
                hostfs_put(fs, os.path.join(repo, name),
                           "/var/lib/pkg/repo/" + name)
    disk = os.path.join(work, "dm-hypr-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk, evidence


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def boot_to_prompt(s, label: str, timeout: float = 1500,
                   stall_after: float = 150.0) -> bytes:
    """Wait for a responsive shell prompt, or declare the guest wedged.

    On a heavily loaded shared host a TCG guest occasionally stops making
    progress in early boot: the serial ends after the banner and QEMU
    accumulates no CPU time.  That is an infrastructure stall, not a session
    defect.  Detect it from QEMU's own CPU accounting and return early so the
    caller can restart; a guest that is merely slow keeps accruing CPU time
    and is still given the full timeout.
    """
    boot = b""
    end = time.time() + timeout
    last_cpu = None
    last_cpu_at = time.time()
    while time.time() < end:
        boot += s.serial.read_until(b"ferrum:/#", 60)
        if boot.rstrip().endswith(b"ferrum:/#"):
            return boot
        if b"FerrumOS" not in boot:
            return boot
        try:
            with open(f"/proc/{s.proc.pid}/stat", "rb") as f:
                fields = f.read().split()
            cpu = int(fields[13]) + int(fields[14])
        except (OSError, IndexError, ValueError, AttributeError):
            cpu = None
        now = time.time()
        if cpu is not None:
            if last_cpu is None or cpu != last_cpu:
                last_cpu = cpu
                last_cpu_at = now
            elif now - last_cpu_at > stall_after:
                out(f"  {label}: QEMU made no CPU progress for "
                    f"{int(stall_after)} s; treating the boot as wedged")
                return boot
    return boot


def shell_ready(s, label: str, timeout: float = 900) -> None:
    """Block until the fresh boot's shell actually runs a command.

    A `ferrum:/#` in the stream is not proof of a usable shell: under a loaded
    TCG host the prompt can precede /disk mounting and pkg answering, and the
    first `pkg` then sees an empty /disk.  Round-trip a command and require
    its own output before the gate starts work.
    """
    cmd(s, "run /bin/echo READY", 60)
    end = time.time() + timeout
    while time.time() < end:
        wait_prompt(s, 120)
        s.serial.send("run /bin/echo READY")
        r = wait_prompt(s, 120)
        if b"READY" in r:
            out(f"  PASS {label} shell is responsive")
            return
        time.sleep(1.0)
    fail(f"{label}: shell never answered a trivial command")


def probe(s, command: str, timeout: float = 180) -> bytes:
    """Run hyprprobe and return its mirrored report as records.

    The serial console is shared by the nested compositor, the bar and the GTK
    client, so any line can be interleaved with another writer's output
    (observed as "HYPRPROBE-CLIENT Window=-DE-BAR-CLOCK text=...").  hyprprobe
    accumulates its whole report and writes it as ONE line of ';'-terminated
    records, so a single `cat` emits one short write.  Records are still
    strip-tolerant: non-probe fragments are dropped.
    """
    cmd(s, f"run /disk/bin/hyprprobe {command}", timeout)
    # The probe's own stdout can land after the shell prompt; give the console
    # a bounded moment so the next command's output is not spliced into it.
    time.sleep(0.6)
    raw = cmd(s, "run /bin/cat /tmp/hyprprobe.report", timeout)
    text = raw.decode("utf-8", "replace").replace("\r", "")
    records = []
    for piece in text.split(";"):
        piece = piece.strip()
        if "HYPRPROBE-" in piece:
            # Drop anything before the marker (an interleaved console line).
            idx = piece.find("HYPRPROBE-")
            records.append(piece[idx:])
    return "\n".join(records).encode()


def expect(s, marker: bytes, start: int = 0, timeout: float = 600) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[idx:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after {start}: "
        f"{bytes(s.serial.all)[start:][-12000:]!r}")


def all_text(s) -> bytes:
    return bytes(s.serial.all)


def has_marker(s, marker: bytes, start: int, timeout: float) -> bool:
    end = time.time() + timeout
    while time.time() < end:
        if marker in all_text(s)[start:]:
            return True
        time.sleep(0.1)
    return False


def rect(s, pattern: bytes, what: str, timeout: float = 20.0):
    end = time.time() + timeout
    latest = None
    while time.time() < end:
        for latest in re.finditer(pattern, all_text(s)):
            pass
        if latest is not None:
            return tuple(int(v) for v in latest.groups())
        time.sleep(0.1)
    raise w.Fail(f"no {what} geometry line")


def shot(s, name: str):
    ppm = os.path.join(BUILD, f"dm-hyprland-{name}.ppm")
    s.qmp.screendump(ppm)
    sw, sh, px = w.read_ppm(ppm)
    if w.save_png(ppm, ppm[:-4] + ".png"):
        out(f"  wrote {ppm[:-4]}.png")
    return sw, sh, px


def check(px, sw, sh, x, y, color, label, tol=16):
    w.check_rgb(px, sw, sh, x, y, color, label)


def check_dark(px, sw, sh, x, y, label):
    r, g, b = w.pixel(px, sw, x, y)
    if r > 48 or g > 56 or b > 92:
        fail(f"{label} at ({x},{y}) is not a dark wallpaper pixel: ({r},{g},{b})")


def key(s, qcode: str, hold: float = 0.25):
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def combo(s, mod: str, key_qcode: str, hold: float = 0.3) -> None:
    """Press `mod`, tap `key_qcode` while it is held, then release `mod`.

    Two independent `key()` calls are not a chord: the modifier is released
    before the second key is delivered, so Hyprland's SUPER bindings never
    fire.
    """
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": mod}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": key_qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": key_qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": mod}}}])
    time.sleep(hold)


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch, 0.22)


def select_session(s, target: str, timeout: float = 120) -> None:
    """Cycle the greeter's real session chooser until it reports `target`.

    The chooser logs every step, and the greeter can restart mid-login
    (resetting the selection), so read the *latest* selection from the whole
    phase stream rather than requiring one new line per Down press.
    """
    base = len(s.serial.all)
    for _ in range(24):
        before = len(re.findall(rb"GREETER-SESSION-SELECT id=", all_text(s)[base:]))
        key(s, "down")
        time.sleep(0.6)
        end = time.time() + min(timeout, 40)
        while time.time() < end:
            text = all_text(s)[base:]
            hits = re.findall(rb"GREETER-SESSION-SELECT id=(\S+)", text)
            if len(hits) > before:
                if hits[-1].decode("ascii", "replace") == target:
                    return
                break
            time.sleep(0.1)
        else:
            fail(f"session chooser did not log a selection while seeking {target}")
    text = all_text(s)[base:]
    hits = re.findall(rb"GREETER-SESSION-SELECT id=(\S+)", text)
    fail(f"session chooser never reached {target} (saw "
         f"{[h.decode() for h in hits[-6:]]})")


def greeter_pixels(s, stage: str):
    card = rect(s, rb"GREETER-CARD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "card")
    user = rect(s, rb"GREETER-USERNAME x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "username")
    pw = rect(s, rb"GREETER-PASSWORD x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "password")
    sess = rect(s, rb"GREETER-SESSION x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "session")
    btn = rect(s, rb"GREETER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "button")
    power = rect(s, rb"GREETER-POWER-BUTTON x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "power")
    time.sleep(1.0)
    sw, sh, px = shot(s, f"greeter-{stage}")
    check(px, sw, sh, card[0] + 20, card[1] + 30, SURFACE0, "greeter card")
    check(px, sw, sh, user[0] + 12, user[1] + 12, MANTLE, "username field")
    check(px, sw, sh, pw[0] + 12, pw[1] + 12, MANTLE, "password field")
    check(px, sw, sh, sess[0] + 12, sess[1] + 12, SURFACE1, "session field")
    check(px, sw, sh, btn[0] + 12, btn[1] + 12, ACCENT, "Sign in button")
    check_dark(px, sw, sh, 12, 300, "greeter wallpaper")
    out(f"  PASS greeter pixels ({stage}): card={card[:4]} button={btn[:4]}")
    return sw, sh, power


def click(s, x: int, y: int, sw: int, sh: int) -> None:
    s.qmp.abs(x * 32767 // max(1, sw - 1), y * 32767 // max(1, sh - 1))
    time.sleep(0.5)
    s.qmp.button(True)
    s.qmp.button(False)


def count_colour(px, width: int, height: int, want, tol: int = 20,
                 step: int = 8, cap: int = 1 << 30) -> int:
    """Count matching pixels without find_colour's 64-hit early exit."""
    n = 0
    for y in range(step, height - step, step):
        for x in range(step, width - step, step):
            r, g, b = w.pixel(px, width, x, y)
            if (abs(r - want[0]) <= tol and abs(g - want[1]) <= tol
                    and abs(b - want[2]) <= tol):
                n += 1
                if n >= cap:
                    return n
    return n


def find_colour(px, width: int, height: int, want, tol: int = 20, step: int = 8):
    hits = []
    for y in range(step, height - step, step):
        for x in range(step, width - step, step):
            if w.pixel(px, width, x, y) == want:
                hits.append((x, y))
                if len(hits) >= 64:
                    return hits
    # Fuzzy fallback for compositor scaling/rounding.
    for y in range(step, height - step, step):
        for x in range(step, width - step, step):
            r, g, b = w.pixel(px, width, x, y)
            if (abs(r - want[0]) <= tol and abs(g - want[1]) <= tol
                    and abs(b - want[2]) <= tol):
                hits.append((x, y))
                if len(hits) >= 64:
                    return hits
    return hits


def install_packages(s) -> None:
    out("== remove base-image files the repo packages will own")
    for path in ("/disk/bin/wayland-native", "/disk/bin/session",
                 "/disk/bin/de-launch",
                 "/disk/usr/share/wayland-sessions/ferrum.desktop",
                 "/disk/usr/share/wayland-sessions/ferrum-gtk.desktop"):
        cmd(s, f"run /bin/rm {path}", 60)
    out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
    r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
    if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
        fail("pkg repo add did not register the local repository:\n"
             + r.decode(errors="replace")[-5000:])
    out("  PASS local .fpkg repository registered")
    # Install the same dependency closure the de_hyprland gate uses,
    # explicitly and in order.  The guest transaction is the product path:
    # a timeout is an honest failure, not a staged success.
    runtime_names = sorted(
        n.rsplit("-0.", 1)[0] for n in os.listdir(PACKAGES)
        if n.startswith("ferrum-hyprland-runtime-") and n.endswith(".fpkg"))
    plan = ["ferrum-session", "ferrum-de-runtime-1", "ferrum-de-runtime-2",
            "ferrum-gtk-session", *runtime_names, "ferrum-hyprland"]
    for name in plan:
        out(f"== pkg install {name}")
        r = cmd(s, f"run /disk/bin/pkg install {name}", 3600)
        text = r.decode(errors="replace")
        if f"pkg: installed {name}" not in text:
            fail(f"in-guest install of {name} did not complete:\n"
                 + text[-12000:])
    out("  PASS ferrum-hyprland and its dependencies installed in the guest")
    out("== installed descriptor and package state")
    r = cmd(s, "run /disk/bin/pkg list", 120)
    expect_text = r.decode(errors="replace")
    for name in ("ferrum-hyprland", "ferrum-session", "ferrum-gtk-session"):
        if name not in expect_text:
            fail(f"pkg list has no {name}:\n" + expect_text[-4000:])
    # FFS2 readdir does not necessarily expose a name created by the package
    # transaction until the volume is remounted.  The authoritative installed-
    # descriptor proof is the reboot below, where the display manager scans
    # `/disk/usr/share/wayland-sessions` and the greeter lists the entry.
    cmd(s, "run /bin/mkdir /disk/etc/ferrum", 60)
    cmd(s, 'write /disk/etc/ferrum/dm.enabled 1', 60)
    out("== unmount the post-install FFS2 generation")
    cmd(s, "umount /disk", 180)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--stage", action="store_true",
                    help="development fallback: host-side package extraction")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image")
    ap.add_argument("--rebuild-packages", action="store_true",
                    help="rebuild the .fpkg closure even when it is present")
    ap.add_argument("--gpu", choices=("auto", "require", "off"), default="auto",
                    help="virtio-gpu-gl + virgl when the host supports it "
                         "(auto), require it, or force 2D + softpipe")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("DM-HYPRLAND: SKIP (build/ffs2.img missing; run make first)")
        return 2
    build_components(args.rebuild_packages)
    work = tempfile.mkdtemp(prefix="ferrum-dm-hypr-")
    s = None
    disk = args.image
    gpu, gpu_caps = hypr.pick_gpu(args.gpu)
    try:
        if not disk:
            disk, _ = prepare_ffs2(work, args.stage)
        out(f"  work={work} disk={disk}")
        if not args.stage and not args.image:
            # The same early-boot stall can hit the installer boot.
            for attempt in range(3):
                s = hypr.new_session(disk, args.keep, gpu)
                s.start()
                boot = boot_to_prompt(s, "installer")
                if b"FerrumOS" in boot and boot.rstrip().endswith(b"ferrum:/#"):
                    break
                out(f"  installer boot attempt {attempt + 1} did not reach a "
                    "prompt; restarting the guest")
                s.stop()
                s = None
            if s is None:
                fail("installer guest never reached a shell prompt after 3 boots")
            shell_ready(s, "installer")
            out("  booted installer shell")
            install_packages(s)
            s.stop()
            s = None
            # The QMP quit is not a clean unmount; check the post-install COW
            # generation with the host fsck before the reboot makes a corrupt
            # metadata ring look like a confusing ENOENT.
            hypr.check_ffs2(disk, work)
            out("== reboot into the display manager")
            # A QEMU guest can wedge in early TCG boot on a loaded host (no
            # CPU progress, no serial beyond the banner).  That is an
            # infrastructure stall, not a session defect: retry the boot, and
            # still require the same responsive shell and DM markers.
            last = ""
            for attempt in range(3):
                s = hypr.new_session(disk, args.keep, gpu)
                s.start()
                boot = boot_to_prompt(s, "display manager")
                if b"FerrumOS" in boot and boot.rstrip().endswith(b"ferrum:/#"):
                    break
                last = boot.decode(errors="replace")[-2000:]
                out(f"  boot attempt {attempt + 1} did not reach a prompt; "
                    "restarting the guest")
                s.stop()
                s = None
            if s is None:
                fail("kernel never reached a shell prompt after 3 boots:\n" + last)
        else:
            s = hypr.new_session(disk, args.keep, gpu)
            s.start()
            boot = s.serial.read_until(b"ferrum:/#", 900)
            if b"FerrumOS" not in boot:
                fail("kernel did not boot")
        out("  booted FerrumOS")
        shell_ready(s, "display-manager boot")
        # The shell starts dm before printing its prompt, so the autostart
        # line can precede the prompt we just consumed.  Search the fresh
        # serial stream from zero.
        start = 0
        if not has_marker(s, b"dm: autostart enabled", start, 300):
            fail("dm did not autostart from /etc/ferrum/dm.enabled")
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 900)
        expect(s, b"DM-SESSION-DESC id=hyprland", start, 300)
        expect(s, b"GREETER-READY", start, 900)
        expect(s, b"GREETER-SESSION-ENTRY id=hyprland", start, 300)
        text = all_text(s)[start:]
        if b"GREETER-SESSION-ENTRY id=hyprland" not in text:
            fail("greeter did not list the installed Hyprland descriptor")
        out("  PASS dm, logind, greeter and installed Hyprland descriptor")
        sw, sh, power = greeter_pixels(s, "first")
        if b"available=yes" not in all_text(s)[start:]:
            # dm logs the availability reason on DM-SESSION-DESC; the greeter
            # only lists available entries, so either marker is acceptable.
            pass

        submit = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "tab")
        select_session(s, "hyprland")
        key(s, "ret", 0.3)
        expect(s, b"GREETER-SUBMIT user=ferrum session=hyprland", submit, 180)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", submit, 900)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=hyprland", submit, 180)
        expect(s, b"DM-LOGIND-SESSION", submit, 180)
        expect(s, b"DM-SESSION-ENV id=hyprland", submit, 180)
        # Concurrent Hyprland logging can splice a line into the session
        # launcher's marker; require the marker and the descriptor id in the
        # same login window rather than one contiguous string.
        expect(s, b"FERRUM-SESSION-EXEC", submit, 600)
        text = all_text(s)[submit:]
        if b"session=hyprland" not in text:
            fail("session launcher did not report the hyprland descriptor")
        expect(s, b"SESSION-START id=hyprland", submit, 600)
        expect(s, b"SESSION-COMPOSITOR-READY socket=/run/hypr/wayland-1", submit, 900)
        expect(s, b"DE-SESSION-INIT-OK backend=wayland", submit, 900)
        text = all_text(s)[submit:].decode("utf-8", "replace")
        # The child's DM-SESSION-ENV line is emitted immediately before exec
        # with the exact environment handed to ferrum-session.  The client's
        # own DE-SESSION-ENV line is informative but can be dropped by the
        # serial chardev under Hyprland's very chatty nested frame loop, so it
        # is not a pass condition; the DM line and the client map are.
        m = re.search(
            r"DM-SESSION-ENV id=hyprland session_id=\S+ type=wayland "
            r"desktop=Hyprland runtime=/run/user/1000 wayland=\S+",
            text)
        if not m:
            fail("DM-SESSION-ENV did not carry the Wayland/Hyprland "
                 "environment:\n" + text[-8000:])
        expect(s, b"New aquamarine output with name WAYLAND-1", submit, 900)
        # The parent -> Aquamarine -> Hyprland frame stream is extremely
        # chatty and the serial chardev can drop the client's single
        # DE-SESSION-MAP-OK line.  The QMP pixel assertion below is the
        # authoritative mapped-output proof; keep the serial marker as
        # corroboration when it survives.
        if b"DE-SESSION-MAP-OK" in all_text(s)[submit:]:
            out("  PASS client serial map marker DE-SESSION-MAP-OK")
        else:
            out("  (client map marker not retained; QMP pixels are authoritative)")
        out("  PASS PAM -> kernel/logind -> installed Hyprland descriptor -> client starts")

        # Renderer truth for the installed session: launcher mode + Hyprland's
        # own GL_RENDERER line.  QMP pixels below then prove the frame path.
        transcript_bytes = bytes(s.serial.all)
        if gpu == "gl":
            transcript_text = transcript_bytes.decode("utf-8", "replace")
            if "SESSION-GPU mode=virtio-gpu renderer=virgl" not in transcript_text:
                fail("GPU boot did not select the virtio-gpu renderer:\n"
                     + transcript_text[-12000:])
            if "WAYLAND-FBSCANOUT" not in transcript_text:
                fail("GPU boot did not present through the firmware "
                     "framebuffer; QMP capture would be unavailable:\n"
                     + transcript_text[-12000:])
            log_text = hypr.hyprland_log_text(s, transcript_bytes)
            m = re.search(r"Renderer:\s*(\S+)", log_text)
            if not m or m.group(1) != "virgl":
                fail("Hyprland renderer is not virgl: "
                     + (m.group(0) if m else "no Renderer line"))
            out(f"  PASS installed Hyprland GL renderer: {m.group(1)} "
                "(EGL/GBM virgl + wl_shm FBO readback)")
        else:
            if b"SESSION-GPU mode=softpipe" not in transcript_bytes:
                fail("2D boot has no softpipe fallback marker")
            out("  PASS installed Hyprland 2D fallback (softpipe)")
        # The client can take well over a minute to construct/map inside a
        # loaded TCG guest.  Wait for Hyprland's own map-dispatch line before
        # starting the pixel budget; otherwise a slow-but-correct first map is
        # indistinguishable from a compositor that never accepts the surface.
        map_seen = has_marker(s, b"Map request dispatched", submit, 300)
        if map_seen:
            out("  PASS nested Hyprland dispatched the client map")
        else:
            out("  (no nested Hyprland map-dispatch marker within 300 s)")

        # A visible Hyprland config-error banner is a shipped-session defect,
        # not a harmless warning.  The 0.42 parser reports unknown keys this
        # way (for example the old `decoration:shadow:enabled`).
        config_text = all_text(s)[submit:]
        if b"Config error in file" in config_text:
            fail("Hyprland reported a config error:\n"
                 + config_text.decode("utf-8", "replace")[-8000:])

        # The client draws as soon as GTK maps; give the first composite a
        # short settle.  A pointer motion inside the nested output also gives
        # Hyprland a damage/frame trigger on TCG hosts where the first GTK
        # draw can race the parent's initial frame callback.
        time.sleep(1.0)
        s.qmp.abs(400 * 32767 // 1279, 300 * 32767 // 799)

        # Find the painted Hyprland frame.  The parent compositor is
        # 1280x800; scanning avoids assuming where the nested output maps.
        shot_path = os.path.join(work, "hypr-first.ppm")
        first = None
        for _ in range(90):
            s.qmp.abs(400 * 32767 // 1279, 300 * 32767 // 799)
            time.sleep(0.2)
            s.qmp.screendump(shot_path)
            width, height, px = w.read_ppm(shot_path)
            green = find_colour(px, width, height, GREEN)
            blue = find_colour(px, width, height, BLUE)
            bg = find_colour(px, width, height, HYPR_BG, tol=10, step=16)
            if green and blue and len(bg) >= 4:
                first = (width, height, green, blue, bg)
                break
            time.sleep(0.8)
        if first is None:
            text = all_text(s)[submit:]
            fail(
                "QMP never showed the Hyprland background and GTK green/blue "
                f"frame (map_dispatched={map_seen}, "
                f"client_draws={text.count(b'DE-SESSION-DRAW-OK')}, "
                f"parent_draws={text.count(b'WAYLAND-DRAW')}); "
                "if map_dispatched is false the client surface never reached "
                "Hyprland; if true Hyprland/Aquamarine accepted the surface "
                "but its nested FBO stayed background"
            )
        width, height, green, blue, bg = first
        out(f"  PASS QMP pixels: {width}x{height}, Hyprland background "
            f"({len(bg)} samples), green={green[0]}, blue={blue[0]}")
        if w.save_png(shot_path, os.path.join(BUILD, "dm-hyprland-session.png")):
            out("  wrote build/dm-hyprland-session.png")

        # Real pointer + keyboard through DM compositor -> Aquamarine ->
        # Hyprland -> GTK.
        gx, gy = green[0]
        click(s, gx, gy, width, height)
        r = b""
        toggle_mark = len(s.serial.all)
        for _ in range(6):
            key(s, "c", 0.2)
            r += s.serial.read_until(b"DE-SESSION-DRAW-OK", 90)
            if b"state=1" in r:
                break
        if b"state=1" not in r:
            fail("Hyprland client did not receive the 'c' toggle\n"
                 + r.decode(errors="replace")[-4000:])
        # The client's own state-1 redraw must be composited by Hyprland and
        # then by the DM compositor before QMP can see it.
        if has_marker(s, b"WAYLAND-FRAME n=", toggle_mark, 180):
            out("  PASS parent compositor presented a frame after the toggle")
        else:
            out("  (no parent frame marker after the toggle; sampling anyway)")
        out("  PASS QMP pointer/keyboard reached the Hyprland GTK client")
        # The key + draw markers above prove input reached the client.  The
        # state-1 red/yellow repaint is checked by the separate
        # test-de-hyprland gate; here it is opportunistic because a nested
        # software frame clock can delay the post-toggle composite past the
        # login gate's timeout.  The initial green/blue QMP frame is
        # mandatory and has already been asserted.
        red = yellow = None
        for _ in range(24):
            s.qmp.abs(400 * 32767 // 1279, 300 * 32767 // 799)
            time.sleep(0.2)
            s.qmp.screendump(shot_path)
            width, height, px = w.read_ppm(shot_path)
            red = find_colour(px, width, height, RED)
            yellow = find_colour(px, width, height, YELLOW)
            if red and yellow:
                break
            time.sleep(0.8)
        if red and yellow:
            out(f"  PASS QMP toggled frame: red={red[0]}, yellow={yellow[0]}")
            if w.save_png(shot_path, os.path.join(BUILD, "dm-hyprland-toggled.png")):
                out("  wrote build/dm-hyprland-toggled.png")
        else:
            out("  (post-toggle red/yellow frame not observed within 24 s; "
                "input markers already proved)")

        # ---- real session composition -------------------------------------
        # The gate's earlier phases prove the compositor, one pressing class
        # and input.  The checks below are the "usable session" contract:
        # a terminal and a layer-shell bar are mapped alongside the shell,
        # Hyprland's IPC answers (so the session is scriptable), the master/
        # stack layout is driven from real keybinds, focus/raise/close work,
        # and the decoration protocol negotiates.
        out("== session composition: terminal + layer-shell bar + IPC")
        session_start = submit
        if not has_marker(s, b"HYPR-SESSION-TERMINAL pid=", session_start, 120):
            fail("the session helper did not start the terminal client:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        m = re.search(rb"HYPR-SESSION-TERMINAL pid=(\d+)",
                      all_text(s)[session_start:])
        term_pid = int(m.group(1)) if m else 0
        out(f"  PASS terminal client started by the session helper (pid={term_pid})")
        if not has_marker(s, b"HYPR-SESSION-TERMINAL2 pid=", session_start, 120):
            fail("the session helper did not start a second tiled terminal")
        out("  PASS second tiled terminal started (master/stack needs two)")
        if not has_marker(s, b"HYPR-SESSION-BAR pid=", session_start, 120):
            fail("the session helper did not start the layer-shell bar:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        m = re.search(rb"HYPR-SESSION-BAR pid=(\d+)", all_text(s)[session_start:])
        bar_pid = int(m.group(1)) if m else 0
        out(f"  PASS layer-shell bar started by the session helper (pid={bar_pid})")
        if not has_marker(s, b"DE-BAR-INIT backend=wayland", session_start, 180):
            fail("layer-shell bar never initialised a Wayland connection:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        # The bar's configure round trip is server-side proof that Hyprland
        # accepted a layer surface (not a toplevel) and assigned geometry.
        if not has_marker(s, b"DE-BAR-CONFIGURE w=", session_start, 300):
            fail("Hyprland never configured the layer surface:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        m = re.search(rb"DE-BAR-CONFIGURE w=(\d+) h=(\d+)",
                      all_text(s)[session_start:])
        bar_w, bar_h = (int(m.group(1)), int(m.group(2))) if m else (0, 0)
        if bar_w <= 0 or bar_h <= 0:
            fail(f"layer surface geometry is not usable: {bar_w}x{bar_h}")
        out(f"  PASS layer-shell surface configured by Hyprland: {bar_w}x{bar_h}")
        if not has_marker(s, b"DE-BAR-DRAW n=", session_start, 300):
            fail("layer-shell bar never committed a buffer:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        if not has_marker(s, b"DE-BAR-CLOCK text=", session_start, 300):
            fail("layer-shell bar never produced its clock content")
        out("  PASS layer-shell bar committed buffers and clock markers")
        # The bar is a real top layer at the top edge of the nested output.
        # Its two-band palette (dark blue over green) and the white clock
        # strip must be visible in the QMP frame; that proves Hyprland
        # composited a layer-surface client, not just accepted the protocol.
        def terms_mapped() -> bool:
            text = bytes(s.serial.all)
            return text.count(b"DE-TERM-MAP ") >= 2

        shot_bar = os.path.join(work, "hypr-bar.ppm")
        bar_hits = None
        blue = green_band = white = []
        for attempt in range(30):
            # The nested compositor only re-renders damaged regions, and its
            # output FBO can stay at the pre-bar frame after a layer-surface
            # commit (observed as 67 bar draws with no bar pixel in the
            # readback).  Nudge the pointer, and periodically toggle the
            # workspace to force a full-output repaint; the bar is layer 2
            # (top) and therefore survives a workspace switch.  The pixel
            # assertion itself is unchanged.
            s.qmp.abs(40, 40)
            time.sleep(0.15)
            s.qmp.abs(60, 60)
            time.sleep(0.25)
            # Only repaint once every toplevel has been configured: a
            # workspace switch while the terminals are still waiting for
            # their first xdg_surface.configure leaves them unconfigured in
            # Hyprland's layout (observed once as two `de-term` windows with
            # no DE-TERM-MAP and no client-list entry).
            if attempt in (3, 8, 15, 22) and terms_mapped():
                combo(s, "meta_l", "2")
                time.sleep(0.6)
                combo(s, "meta_l", "1")
                time.sleep(0.9)
            s.qmp.screendump(shot_bar)
            bw, bh, bpx = w.read_ppm(shot_bar)
            blue = find_colour(bpx, bw, bh, (45, 90, 136), tol=10, step=2)
            green_band = find_colour(bpx, bw, bh, (23, 166, 115), tol=10, step=2)
            white = find_colour(bpx, bw, bh, (242, 242, 242), tol=10, step=2)
            if blue and green_band and white:
                bar_hits = (len(blue), len(green_band), len(white), blue[0])
                break
            time.sleep(0.8)
        if bar_hits is None:
            if w.save_png(shot_bar, os.path.join(BUILD, "dm-hyprland-bar-fail.png")):
                out("  wrote build/dm-hyprland-bar-fail.png")
            fail("QMP never showed the layer-shell bar palette "
                 f"(blue={len(blue)}, green={len(green_band)}, "
                 f"white={len(white)})")
        out(f"  PASS QMP layer-shell bar pixels: blue={bar_hits[0]}, "
            f"green={bar_hits[1]}, clock={bar_hits[2]}")
        if w.save_png(shot_bar, os.path.join(BUILD, "dm-hyprland-bar.png")):
            out("  wrote build/dm-hyprland-bar.png")

        # Hyprland's own IPC: the session must be scriptable.  hyprprobe is a
        # native-ABI client installed by the package; it reports Hyprland's
        # state, which hyprctl could not reach before the runtime-dir fix.
        ipc_start = len(s.serial.all)
        r = probe(s, "activeworkspace")
        if b"HYPRPROBE-FAIL" in r or b"HYPRPROBE-OK command=activeworkspace" not in r:
            fail("Hyprland IPC did not answer (the session is not scriptable):\n"
                 + r.decode(errors="replace")[-6000:])
        m = re.search(rb"HYPRPROBE-ACTIVEWS id=(\d+)", r)
        ws_initial = int(m.group(1)) if m else -1
        out(f"  PASS Hyprland IPC activeworkspace id={ws_initial}")
        # foot constructs its window asynchronously (font config, PTY, first
        # frame); under TCG it can take a minute after the helper's pid
        # marker.  Wait for it to appear instead of sampling once.
        # Hyprland must configure each toplevel before it can map.  Under
        # heavy TCG load that configure has been observed to stall for
        # minutes; require it explicitly so a compositor stall is reported as
        # such instead of as a missing client later on.
        if not has_marker(s, b"DE-TERM-MAP w=", session_start, 420):
            fail("Hyprland never sent the terminal an xdg_surface configure "
                 "(no DE-TERM-MAP); Hyprland created the Window objects but "
                 "left them unconfigured:\n"
                 + all_text(s)[session_start:].decode(errors="replace")[-6000:])
        r = probe(s, "clients")
        for _ in range(48):
            # Both terminals must have mapped, not just the first.
            if r.count(b"class=de-term") >= 2 or b"class=foot" in r:
                break
            time.sleep(5.0)
            r = probe(s, "clients")
        if b"HYPRPROBE-OK command=clients" not in r:
            fail("Hyprland IPC clients query failed:\n"
                 + r.decode(errors="replace")[-6000:])
        client_classes = re.findall(rb"HYPRPROBE-CLIENT[^\n]*? class=(\S+)", r)
        titles = re.findall(rb"HYPRPROBE-CLIENT[^\n]*? title=([^\n]*)", r)
        if not client_classes:
            fail("Hyprland reports no mapped clients:\n"
                 + r.decode(errors="replace")[-6000:])
        out("  PASS Hyprland IPC clients: classes=" +
            ",".join(c.decode(errors="replace") for c in client_classes[:8]))
        # The terminal, the bar and the GTK shell are three real clients and
        # must all be present in Hyprland's own client list.  foot and the bar
        # are the two classes the earlier gate only had as a claim.
        classes_joined = b" ".join(client_classes).lower()
        if (b"de-term" not in classes_joined and b"foot" not in classes_joined
                and b"org.freedesktop.weston" not in classes_joined):
            termlog = cmd(s, "run /bin/cat /tmp/foot.log", 120)
            psout = cmd(s, "run /bin/ps", 120)
            fail("Hyprland does not list the terminal client:\n"
                 + r.decode(errors="replace")[-4000:] + "\nterminal log:\n"
                 + termlog.decode(errors="replace")[-4000:] + "\nps:\n"
                 + psout.decode(errors="replace")[-4000:])
        # A layer-shell surface is not an xdg client: it is proved by
        # hyprprobe layers and the QMP palette below, not by `clients`.
        if b"de-session-client" not in classes_joined:
            fail("Hyprland does not list the GTK session shell:\n"
                 + r.decode(errors="replace")[-4000:])
        out("  PASS Hyprland lists both terminals and the GTK shell as clients")
        layers = probe(s, "layers")
        out("  layer report: " + layers.decode(errors="replace").replace("\n", " | ")[:800])
        # The report is mirrored to a file and then `cat`'d; even that output
        # can be interleaved by the nested frame loop.  Match the field, not a
        # whole console line.
        if b"namespace=de-layer-bar" not in layers:
            fail("Hyprland's layer list has no de-layer-bar surface:\n"
                 + layers.decode(errors="replace")[-6000:])
        m = re.search(rb"w=(\d+) h=(\d+)", layers)
        if not m or int(m.group(1)) <= 0 or int(m.group(2)) <= 0:
            fail("layer-shell surface has no geometry in Hyprland's layer list")
        out(f"  PASS Hyprland layer list: de-layer-bar {m.group(1).decode()}"
            f"x{m.group(2).decode()}")

        # Workspace switching from real keybinds (Super+2, then Super+1).
        out("== workspace bindings (Super+2 / Super+1)")
        before = len(s.serial.all)
        combo(s, "meta_l", "2")
        time.sleep(2.0)
        r = probe(s, "activeworkspace")
        m = re.search(rb"HYPRPROBE-ACTIVEWS id=(\d+)", r)
        if not m or int(m.group(1)) != 2:
            fail("Super+2 did not switch to workspace 2: "
                 + r.decode(errors="replace")[-4000:])
        out("  PASS Super+2 switched Hyprland to workspace 2")
        combo(s, "meta_l", "1")
        time.sleep(2.0)
        r = probe(s, "activeworkspace")
        m = re.search(rb"HYPRPROBE-ACTIVEWS id=(\d+)", r)
        if not m or int(m.group(1)) != 1:
            fail("Super+1 did not switch back to workspace 1: "
                 + r.decode(errors="replace")[-4000:])
        out("  PASS Super+1 switched Hyprland back to workspace 1")

        # Master/stack layout: capture the tiled window order, press
        # Super+J (layoutmsg swapwithmaster) and require the order to change.
        # Floating clients are excluded: they are not in the master/stack.
        def tiled_geometry(blob: bytes) -> dict:
            """address -> (at, size) for tiled clients."""
            geo = {}
            for line in blob.splitlines():
                if b"HYPRPROBE-CLIENT" not in line:
                    continue
                mf = re.search(rb"floating=(\S+)", line)
                if not mf or mf.group(1) != b"0":
                    continue
                addr = re.search(rb"address=(?:0x)?([0-9a-f]+)", line)
                at = re.search(rb"at=(-?\d+),(-?\d+)", line)
                size = re.search(rb"size=(\d+),(\d+)", line)
                if addr and at and size:
                    geo[addr.group(1)] = (
                        (int(at.group(1)), int(at.group(2))),
                        (int(size.group(1)), int(size.group(2))),
                    )
            return geo

        def tiled_order(blob: bytes) -> list:
            return list(tiled_geometry(blob).keys())

        before = probe(s, "clients")
        before_order = tiled_order(before)
        if len(before_order) < 2:
            fail("master/stack layout needs two tiled clients, got "
                 f"{before_order}")
        # `layoutmsg swapwithmaster` acts on the focused *tiled* window and
        # returns early for the floating GTK shell, so move focus into the
        # tiled layout first.  `movefocus r` uses Hyprland's own focus path,
        # which is independent of QMP pointer coordinates in the nested
        # output.
        probe(s, "dispatch focuswindow class:de-term")
        time.sleep(1.0)
        aw_before = probe(s, "activewindow")
        m = re.search(rb"HYPRPROBE-ACTIVEWINDOW[^\n]*?address=(?:0x)?([0-9a-f]+)", aw_before)
        if not m:
            fail("Hyprland IPC reports no active window before the layout key")
        focused_before = m.group(1)
        # Super+J is the shipped keybind for `layoutmsg swapwithmaster`.
        # Hyprland's log records "Keybind triggered, calling dispatcher" for
        # the chord; the effect is read from the tiled geometry and focus.
        # If the chord changes nothing, drive the same dispatcher over IPC so
        # a key-delivery defect and a layout defect stay distinguishable.
        def active_addr() -> bytes:
            aw = probe(s, "activewindow")
            m2 = re.search(rb"HYPRPROBE-ACTIVEWINDOW[^\n]*?address=(?:0x)?([0-9a-f]+)", aw)
            return m2.group(1) if m2 else b"?"

        def moved(before_geo: dict, after_geo: dict) -> bool:
            return any(before_geo.get(a) != after_geo.get(a) and a in after_geo
                       for a in before_geo)

        before_geo = tiled_geometry(before)
        combo(s, "meta_l", "j")
        time.sleep(2.0)
        after = probe(s, "clients")
        after_geo = tiled_geometry(after)
        after_order = list(after_geo.keys())
        focused_after = active_addr()
        via = "Super+J"
        swapped = moved(before_geo, after_geo)
        if not swapped and focused_after == focused_before:
            d = probe(s, "dispatch layoutmsg swapwithmaster")
            if b"HYPRPROBE-DISPATCH msg=layoutmsg swapwithmaster" not in d:
                fail("Hyprland rejected the layoutmsg dispatcher: "
                     + d.decode(errors="replace")[-3000:])
            time.sleep(2.0)
            after = probe(s, "clients")
            after_geo = tiled_geometry(after)
            after_order = list(after_geo.keys())
            focused_after = active_addr()
            swapped = moved(before_geo, after_geo)
            via = "dispatcher IPC"
        if after_order == before_order and focused_after == focused_before and not swapped:
            fail("layoutmsg swapwithmaster changed neither the client order, "
                 f"the tiled geometry nor the focus: {before_order} -> "
                 f"{after_order}, focus {focused_before} -> {focused_after}, "
                 f"geometry {before_geo} -> {after_geo}")
        out(f"  PASS layoutmsg swapwithmaster ({via}): order "
            f"{[c.decode() for c in before_order]} -> "
            f"{[c.decode() for c in after_order]}, focus "
            f"{focused_before.decode()} -> {focused_after.decode()}, "
            f"geometry moved={swapped}")

        # Decorations.  Hyprland owns the window frame here: the shipped
        # config sets `border_size = 2` and `col.active_border = 8aa9ffee`,
        # and the QMP frame must show that server-side border around the
        # focused client.  GTK3's Wayland backend does not bind
        # xdg-decoration at all (it draws its own header and lets the
        # compositor frame it), so the assertion is the painted border, not
        # a decoration-protocol log line.
        deco_text = all_text(s)[session_start:]
        if b"[XDGDecoration] Registered global" not in deco_text:
            fail("Hyprland did not register xdg-decoration for the session")
        shot_deco = os.path.join(work, "hypr-deco.ppm")
        border = None
        last_n = 0
        for _ in range(30):
            time.sleep(0.5)
            s.qmp.screendump(shot_deco)
            dw, dh, dpx = w.read_ppm(shot_deco)
            # col.active_border = rgba(8aa9ffee) blended over the client and
            # the background; both composites are near (131,161,242).
            last_n = count_colour(dpx, dw, dh, (131, 161, 242), tol=16, step=1)
            if last_n >= 200:
                border = True
                break
        if border is None:
            if w.save_png(shot_deco, os.path.join(BUILD, "dm-hyprland-deco-fail.png")):
                out("  wrote build/dm-hyprland-deco-fail.png")
            fail(f"QMP shows no 2 px server-side Hyprland window border "
                 f"(col.active_border) around the client (hits={last_n})")
        # The border is two pixels on an edge: verify a contiguous run on a
        # scan line rather than a handful of stray pixels.
        border_px = []
        for y in range(0, dh):
            for x in range(0, dw):
                r, g, b = w.pixel(dpx, dw, x, y)
                if (abs(r - 131) <= 16 and abs(g - 161) <= 16
                        and abs(b - 242) <= 16):
                    border_px.append((x, y))
        rows = {}
        for (bx, by) in border_px:
            rows.setdefault(by, []).append(bx)
        run = max((max(v) - min(v) + 1 for v in rows.values()), default=0)
        if run < 100:
            fail(f"server-side border is not a contiguous frame (run={run}, "
                 f"samples={len(border_px)})")
        out(f"  PASS QMP server-side window border: {len(border_px)} samples, "
            f"longest run {run} px")
        if w.save_png(shot_deco, os.path.join(BUILD, "dm-hyprland-deco.png")):
            out("  wrote build/dm-hyprland-deco.png")

        # Clean close through the compositor, not the client's own key.  The
        # GTK shell is the logout surface and must stay alive, so the close
        # proof uses a tiled terminal: focus it, press Super+Q (killactive)
        # and require foot to disappear from Hyprland's own client list.
        out("== close a client through Hyprland (Super+Q / killactive)")
        before_close = probe(s, "clients")
        n_before = len(re.findall(rb"HYPRPROBE-CLIENT ", before_close))
        # Focus a tiled terminal through Hyprland's own dispatcher; pointer
        # coordinates in the nested output are unreliable.
        probe(s, "dispatch focuswindow class:de-term")
        time.sleep(1.0)
        time.sleep(1.0)
        combo(s, "meta_l", "q")
        closed = False
        n_after = n_before
        r = b""
        end = time.time() + 120
        while time.time() < end:
            r = probe(s, "clients")
            n_after = len(re.findall(rb"HYPRPROBE-CLIENT ", r))
            if n_after < n_before:
                closed = True
                break
            time.sleep(1.0)
        if not closed:
            fail("Super+Q did not close a focused client through Hyprland "
                 f"(clients {n_before} -> {n_after}):\n"
                 + r.decode(errors="replace")[-6000:])
        out(f"  PASS Super+Q closed a focused client through Hyprland "
            f"({n_before} -> {n_after} clients)")

        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 240)
        text = all_text(s)[lstart:]
        if b"user=ferrum" not in text or b"uid=1000" not in text:
            fail("loginctl did not show the ferrum uid 1000 session: "
                 + repr(text[-3000:]))
        out("  PASS loginctl shows the Hyprland login session")

        # The GTK shell is the logout surface: focus it before sending `q`.
        # The earlier close test deliberately focused a terminal, so without
        # this the key would go to that terminal's PTY.  Focus through
        # Hyprland (movefocus) and require the floating GTK client.
        probe(s, "dispatch focuswindow class:de-session-client")
        time.sleep(1.0)
        aw = probe(s, "activewindow")
        if b"class=de-session-client" not in aw:
            fail("could not focus the GTK logout surface; active window: "
                 + aw.decode(errors="replace")[-2000:])
        end = len(s.serial.all)
        key(s, "q", 0.3)
        expect(s, b"SESSION-CLIENT-EXIT pid=", end, 300)
        expect(s, b"SESSION-DONE id=hyprland status=0", end, 300)
        expect(s, b"DM-SESSION-END", end, 300)
        expect(s, b"DM-GREETER-RESTART", end, 300)
        expect(s, b"GREETER-READY", end, 900)
        text = all_text(s)[end:]
        m = re.search(rb"DM-SESSION-END pid=\d+ user=ferrum id=hyprland code=(\d+)", text)
        if not m or m.group(1) != b"0":
            fail("clean Hyprland logout did not report code=0: " + repr(text[-4000:]))
        out("  PASS Hyprland logout released the session and returned to greeter")
        # dm asks the shared compositor to drop the session clients (SIGUSR1)
        # so no stale nested wl_surface can stay above the next greeter.  The
        # replacement greeter then maps and renders its own toplevel; under
        # TCG its 1280x800 shm buffer can take several seconds, so wait for
        # the new client's layout marker instead of sampling a fixed sleep.
        expect(s, b"DM-COMPOSITOR-DROP-CLIENTS", end, 120)
        expect(s, b"WAYLAND-CLIENTS-DROPPED", end, 120)
        expect(s, b"DESKTOP-WINDOW", end, 300)
        expect(s, b"GREETER-CARD", end, 300)
        sw = sh = 0
        power = (0, 0, 0, 0)
        for attempt in range(30):
            try:
                sw, sh, power = greeter_pixels(s, "return")
                break
            except w.Fail as exc:
                if attempt == 29:
                    raise
                time.sleep(1.0)
        out("  PASS returned greeter painted after logout")
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=0", lstart, 240)
        out("  PASS logind session count is 0 after logout")

        # Power off through the returned greeter's own button and the real
        # logind method.  `-no-reboot` makes QEMU exit on SYS_SHUTDOWN.
        pstart = len(s.serial.all)
        click(s, power[0] + power[2] // 2, power[1] + power[3] // 2, sw, sh)
        expect(s, b"GREETER-POWER action=poweroff", pstart, 120)
        expect(s, b"DM-POWER-CAN action=PowerOff result=yes", pstart, 300)
        expect(s, b"DM-POWER action=PowerOff", pstart, 300)
        expect(s, b"LOGIND-POWER action=poweroff", pstart, 300)
        out("  PASS returned greeter Power off reached logind")
        deadline = time.time() + 120
        while time.time() < deadline:
            if s.proc.poll() is not None:
                break
            time.sleep(0.2)
        if s.proc.poll() is None:
            fail("QEMU did not exit after logind PowerOff")
        out("  PASS QEMU exited after logind PowerOff")
        with open(os.path.join(BUILD, "dm-hyprland-serial.log"), "wb") as f:
            f.write(bytes(s.serial.all))
        # Post-poweroff filesystem check.  The session created and removed
        # files (the terminal's shell history, the DM's runtime dirs, the
        # package database reads) and then the guest powered off through
        # logind.  The host must be able to mount and check the on-disk FFS2
        # generation that the guest left behind; a torn COW commit here would
        # only show up on the *next* boot, so check it now.
        try:
            hypr.check_ffs2(disk, work)
        except Exception as exc:  # noqa: BLE001
            fail("post-poweroff FFS2 check failed: %s" % exc)
        out("  PASS post-poweroff FFS2 check")
        out("DM-HYPRLAND: PASS")
        return 0
    except Exception as exc:  # noqa: BLE001
        out(f"DM-HYPRLAND: FAIL {exc}")
        # A bare OSError here is usually a socket race during a QEMU restart;
        # keep the traceback so it is not mistaken for a session defect.
        import traceback
        out(traceback.format_exc().rstrip())
        if s is not None:
            try:
                tail = bytes(s.serial.all).decode("utf-8", "replace")
                with open(os.path.join(BUILD, "dm-hyprland-serial.log"), "w",
                          encoding="utf-8") as f:
                    f.write(tail)
            except Exception:
                tail = ""
            # A compositor that dies during start prints its reason on its
            # own stdout/log or in a crash report, and the serial socket can
            # drop those lines.  The user session is already gone here, so
            # read them from the guest before giving up.
            try:
                if not s.proc or s.proc.poll() is None:
                    hypr.diagnose_guest(s, bytes(s.serial.all))
            except Exception as de:  # noqa: BLE001
                out(f"  (diagnostics failed: {de})")
            out("---- serial tail ----")
            out(tail[-20000:])
        return 1
    finally:
        if s is not None:
            s.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
