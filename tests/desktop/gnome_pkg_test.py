#!/usr/bin/env python3
"""FerrumOS installable-GNOME gate: `.fpkg` -> `ferrum-session` -> pixels.

This is the package-level counterpart of `gnome_test.py`.  It starts from a
fresh BIOS image with only the native base tools and the local `.fpkg`
repository, installs the desktop runtime, the session launcher and the real
GNOME package with the guest `pkg` manager, then starts the packaged session
through `ferrum-session --session gnome` and requires the mapped GNOME
toplevel in QMP pixels.

What the gate proves:

  * `pkg repo add` + `pkg install` of a ~250 MiB `FERRPKG2` package and its
    `ferrum-de-runtime-*` dependencies from a local repository;
  * the installed `gnome.desktop` descriptor is listed by the session parser
    at `/disk/usr/share/wayland-sessions`;
  * the session bus, outer Xwayland, X11 redirect WM, EGL probe and the real
    Ubuntu GNOME Shell 46.0 / mutter 46.2 / GJS 1.80.2 are started by the
    packaged `gnome-launch --gnome-session`;
  * the GNOME toplevel is mapped by the native `wl_shm` compositor and the
    QMP scanout has the dark top bar, bright Activities text and wallpaper;
  * killing the shell returns the session and the FerrumOS shell prompt, and
    `shutdown` ends the boot cleanly.

Run:
    tests/desktop/gnome_pkg_test.py [--keep] [--accel auto|kvm|tcg]
        [--image PATH] [--prebuilt-packages DIR] [--evidence DIR]
    tests/desktop/gnome_pkg_test.py --image INSTALLED --installed [--verify]

`--installed` boots an image that already contains the four packages (for a
reboot-persistence check) and skips repo registration and installation.  It
checks `pkg list`, the session descriptor and the session path; `--verify`
adds the timed full-payload `pkg verify`.  The fresh-install path always runs
the verify.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time
from collections import Counter

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))

os.environ["PATH"] = (os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep
                      + os.environ.get("PATH", ""))
os.environ.setdefault("QEMU_SLOTS", "1")
# A shared build host runs several agents; a broad cleanup that matches
# "ferrum-*" must not take this gate's QEMU/serial socket with it.  Use a
# neutral temp prefix for this gate only.
os.environ.setdefault("FERRUM_QEMU_TMP_PREFIX", "qemu-gnome-")

import wayland_test as w  # noqa: E402

KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
PKG_ELF = os.path.join(BUILD, "user", "pkg.elf")
SESSION_ELF = os.path.join(BUILD, "user", "session.elf")
DBUSD = os.path.join(BUILD, "diskbin", "dbusd")
FERRUM_SESSION = os.path.join(BUILD, "diskbin", "ferrum-session")
FERRUM_KILL = os.path.join(BUILD, "ferrum-kill")
TIMERFD_PROBE = os.path.join(BUILD, "timerfd-probe")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FSCK = os.path.join(ROOT, "ffs2", "bin", "fsck.ffs2")
MKFFS2 = os.path.join(ROOT, "tools", "mkffs2.py")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
DE_PACKAGES = os.path.join(ROOT, "tests", "desktop", "de_packages.py")

BASE_IMAGE = os.path.join(BUILD, "gnome-pkg-base.img")
BASE_STAMP = BASE_IMAGE + ".manifest"
REPO = os.path.join(BUILD, "packages")
LOG = os.path.join(BUILD, "gnome-pkg-test.log")
SERIAL_LOG = os.path.join(BUILD, "gnome-pkg-serial.log")
REPORT = os.path.join(BUILD, "gnome-pkg-report.json")
PACKAGES_JSON = os.path.join(BUILD, "gnome-pkg-packages.json")
VRAM_MB = 1536
FS_MB = 1280
DISK_MB = 1536


class Fail(Exception):
    pass


def log(msg: str = "") -> None:
    print(msg, flush=True)
    os.makedirs(os.path.dirname(LOG), exist_ok=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, timeout: float = 3600,
        quiet: bool = False, env: dict | None = None) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       env=env)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), (r.stdout or "")[-4000:],
                    (r.stderr or "")[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        log("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def build_tools() -> None:
    """Build the guest pieces this gate installs/injects when make did not."""
    require(STAGE1, "run make")
    require(STAGE2, "run make")
    require(KERNEL, "run make kernel")
    require(HOSTFS, "run make hostfs")
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    if not os.path.exists(PKG_ELF) or not os.path.exists(SESSION_ELF):
        log("  build pkg + session from source")
        flags = [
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
        os.makedirs(os.path.dirname(PKG_ELF), exist_ok=True)
        run(["rustc", *flags, os.path.join(ROOT, "user/programs/pkg.rs"),
             "-o", PKG_ELF], env=env)
        run(["rustc", *flags, os.path.join(ROOT, "user/programs/session.rs"),
             "-o", SESSION_ELF], env=env)
    for path, hint in ((DBUSD, "run make"),
                       (FERRUM_SESSION, "run make test-dm")):
        require(path, hint)
    native = os.path.join(BUILD, "diskbin", "wayland-native")
    if not os.path.exists(native):
        run([os.path.join(ROOT, "user/wayland/build.sh")], env=env, timeout=1800)
    if not os.path.exists(FERRUM_KILL):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/ferrum_kill.c"), "-o", FERRUM_KILL])
    if not os.path.exists(TIMERFD_PROBE):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/timerfd_probe.c"),
             "-o", TIMERFD_PROBE])
    launcher = os.path.join(BUILD, "de-launch")
    if not os.path.exists(launcher):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/de_launch.c"), "-o", launcher])
    client = os.path.join(BUILD, "de-session-client")
    if not os.path.exists(client):
        if not shutil.which("pkg-config"):
            raise Fail("pkg-config missing; install libgtk-3-dev")
        cflags = subprocess.run(["pkg-config", "--cflags", "gtk+-3.0"],
                                capture_output=True, text=True, check=True).stdout.split()
        libs = subprocess.run(["pkg-config", "--libs", "gtk+-3.0"],
                              capture_output=True, text=True, check=True).stdout.split()
        run(["gcc", "-O2", "-Wall", "-Wextra", *cflags,
             os.path.join(ROOT, "tests/desktop/de_session_client.c"),
             "-o", client, *libs])


def package_names(packages: str) -> list[str]:
    return sorted(n for n in os.listdir(packages) if n.endswith(".fpkg"))


def is_gnome_runtime_package(name: str) -> bool:
    """True for `ferrum-gnome-46.2-...`, not `ferrum-gnome-session-...`.

    The session package shares the `ferrum-gnome-` prefix.  A bare prefix
    test therefore skipped building the real 250 MiB shell package whenever
    only the session package was present, and the guest then correctly
    rejected `pkg install ferrum-gnome`.
    """
    return (name.startswith("ferrum-gnome-")
            and not name.startswith("ferrum-gnome-session-"))


def index_package_names() -> set[str]:
    """Package names advertised by build/packages/index.json."""
    try:
        with open(os.path.join(REPO, "index.json"), encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, ValueError):
        return set()
    return {p.get("name") for p in data.get("packages", [])
            if isinstance(p, dict) and p.get("name")}


def has_package(names: list[str], want: str) -> bool:
    if want == "ferrum-gnome":
        return (any(is_gnome_runtime_package(n) for n in names)
                and "ferrum-gnome" in index_package_names())
    return any(n.startswith(want + "-") for n in names)


def build_packages(packages: str, rebuild: bool) -> None:
    # de_packages.py (below) owns the repository contents; deleting it here
    # after a --rebuild would destroy the freshly built index.  --rebuild
    # forces the GNOME package through de_packages.py instead.
    require(os.path.join(packages, "index.json"),
            "run tests/desktop/de_packages.py --gnome")
    names = package_names(packages)
    for want in ("ferrum-de-runtime-1", "ferrum-de-runtime-2",
                 "ferrum-session", "ferrum-gnome"):
        if not has_package(names, want):
            raise Fail(f"{packages} has no {want} package")
    log("  packages: " + ", ".join(names))


def build_gnome_package(rebuild: bool) -> None:
    names = package_names(REPO) if os.path.isdir(REPO) else []
    # A Hyprland-only de_packages.py run can leave the .fpkg file in place but
    # rewrite index.json without it.  The guest installs from the index, so
    # require both the payload and its index entry before skipping the build.
    have = (any(is_gnome_runtime_package(n) for n in names)
            and "ferrum-gnome" in index_package_names())
    if rebuild or not have:
        log("  build the .fpkg repository (including ferrum-gnome)")
        cmd = [sys.executable, DE_PACKAGES, "--out", REPO, "--gnome"]
        if rebuild:
            cmd.append("--gnome-force")
        run(cmd, timeout=7200)


def base_manifest(packages: str) -> str:
    h = hashlib.sha256()
    h.update(f"fs={FS_MB}\n".encode())
    for path in (KERNEL, STAGE1, STAGE2, PKG_ELF, DBUSD, FERRUM_SESSION,
                 FERRUM_KILL, TIMERFD_PROBE):
        st = os.stat(path)
        h.update(f"{path}\t{st.st_size}\t{st.st_mtime_ns}\n".encode())
    fonts = os.path.join(ROOT, "system/fonts/fonts.conf")
    st = os.stat(fonts)
    h.update(f"{fonts}\t{st.st_size}\t{st.st_mtime_ns}\n".encode())
    for name in package_names(packages):
        path = os.path.join(packages, name)
        st = os.stat(path)
        h.update(f"{name}\t{st.st_size}\t{st.st_mtime_ns}\n".encode())
    return h.hexdigest()


def build_base_image(work: str, packages: str, force: bool) -> str:
    """Create (or reuse) the pre-install BIOS disk image."""
    manifest = base_manifest(packages)
    if (not force and os.path.exists(BASE_IMAGE) and os.path.exists(BASE_STAMP)
            and open(BASE_STAMP, encoding="utf-8").read().strip() == manifest):
        log(f"  reuse {BASE_IMAGE} (manifest match)")
        return BASE_IMAGE
    fs = os.path.join(work, "base-ffs2.img")
    log(f"  mkffs2 {FS_MB} MiB base filesystem")
    run([sys.executable, MKFFS2, "--out", fs, "--size-mb", str(FS_MB),
         "--label", "GNOME",
         "--put", PKG_ELF, "/bin/pkg",
         "--put", DBUSD, "/bin/dbusd",
         "--put", FERRUM_SESSION, "/bin/ferrum-session",
         "--put", FERRUM_KILL, "/bin/ferrum-kill",
         "--put", TIMERFD_PROBE, "/bin/timerfd-probe",
         "--put", os.path.join(ROOT, "system/fonts/fonts.conf"),
         "/etc/fonts/fonts.conf"], quiet=True)
    pairs = []
    for name in sorted(os.listdir(packages)):
        if name.endswith((".fpkg", ".json")):
            pairs.append((os.path.join(packages, name),
                          "/var/lib/pkg/repo/" + name))
    put_list = os.path.join(work, "repo-put.txt")
    with open(put_list, "w", encoding="utf-8") as f:
        for host, guest in pairs:
            f.write(f"{host}\t{guest}\n")
    log(f"  inject {len(pairs)} repository files "
        f"({sum(os.path.getsize(h) for h, _ in pairs) // (1 << 20)} MiB)")
    run([HOSTFS, "--image", fs, "--put-list", put_list], timeout=3600)
    disk = os.path.join(work, "base-disk.img")
    run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk,
         "--size-mb", str(DISK_MB)], quiet=True)
    shutil.copyfile(disk, BASE_IMAGE)
    with open(BASE_STAMP, "w", encoding="utf-8") as f:
        f.write(manifest + "\n")
    log(f"  {BASE_IMAGE} ({os.path.getsize(BASE_IMAGE) // (1 << 20)} MiB apparent)")
    return BASE_IMAGE


def prompt(s, timeout: float = 600) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 600) -> bytes:
    time.sleep(0.5)
    s.serial.drain()
    s.serial.send(line)
    return prompt(s, timeout)


WALLPAPER_JS = (
    "const Gio=imports.gi.Gio;const G=imports.gi.GdkPixbuf;"
    "let s=Gio.Settings.new('org.gnome.desktop.background');"
    "let uri=s.get_string('picture-uri');print('WALLPAPER-URI',uri);"
    "print('WALLPAPER-OPTIONS',s.get_string('picture-options'));"
    "print('WALLPAPER-PRIMARY',s.get_string('primary-color'));"
    "let p=G.Pixbuf.new_from_file(Gio.File.new_for_uri(uri).get_path());"
    "print('WALLPAPER-PROBE',p.get_width(),p.get_height());"
    "print('WALLPAPER-CHANNELS',p.get_n_channels(),p.get_rowstride());"
)

# The kernel monitor's `write` line is bounded to 512 bytes, so each probe
# script must stay below that.  This one isolates GIO's async content-type
# query: GNOME Shell's Background._loadFile() awaits it before it ever calls
# set_file(), and a query that never finishes leaves the primary colour.
QUERY_JS = (
    "const Gio=imports.gi.Gio,GLib=imports.gi.GLib;"
    "let f=Gio.File.new_for_path('/usr/share/backgrounds/gnome/adwaita-l.jpg');"
    "print('Q-SYNC',f.query_info('standard::content-type',0,null)"
    ".get_content_type());let l=GLib.MainLoop.new(null,false);"
    "f.query_info_async('standard::content-type',0,0,null,(o,r)=>{"
    "print('Q-ASYNC',f.query_info_finish(r).get_content_type());l.quit();});"
    "GLib.timeout_add_seconds(45,()=>{print('Q-TIMEOUT');l.quit();return false;});"
    "l.run();print('Q-DONE');"
)
print('WALLPAPER_JS', len(WALLPAPER_JS)+len('write /tmp/wallpaper-probe.js '))
print('QUERY_JS', len(QUERY_JS)+len('write /tmp/q.js '))


def run_wallpaper_probe(s) -> str:
    """Prove the staged wallpaper resolves and decodes in the session env.

    This runs through the packaged `gnome-launch` exec path, so it uses the
    same /usr publication, GSettings schemas, GdkPixbuf loaders and locale as
    GNOME Shell.  A gradient screenshot is not ambiguous any more: a missing
    file, a bad /usr/share/backgrounds directory or an unloadable JPEG fails
    here before the compositor starts.
    """
    log("== wallpaper staging probe")
    ver = cmd(s, "linux /disk/bin/gnome-launch --display :9 "
                 "/disk/bin/gjs --version", 120)
    log("  " + ver.decode("utf-8", "replace").strip().splitlines()[-1])
    cmd(s, "write /tmp/wallpaper-probe.js " + WALLPAPER_JS, 120)
    shown = cmd(s, "cat /tmp/wallpaper-probe.js", 120)
    log("  probe script: " + shown.decode("utf-8", "replace").strip()[-300:])
    r = cmd(s, "linux /disk/bin/gnome-launch --display :9 "
               "/disk/bin/gjs /tmp/wallpaper-probe.js", 300)
    text = r.decode("utf-8", "replace")
    if b"WALLPAPER-URI" not in r:
        raise Fail("wallpaper probe did not query GSettings:\n" + text[-5000:])
    if b"WALLPAPER-PROBE 1280 800" not in r:
        raise Fail("wallpaper image did not load at 1280x800:\n"
                   + text[-5000:])
    log("  PASS " + " | ".join(
        line for line in text.splitlines() if "WALLPAPER-" in line))
    cmd(s, "write /tmp/q.js " + QUERY_JS, 120)
    r = cmd(s, "linux /disk/bin/gnome-launch --display :9 "
               "/disk/bin/gjs /tmp/q.js", 300)
    qtext = r.decode("utf-8", "replace")
    qlines = [line for line in qtext.splitlines() if line.startswith("Q-")]
    log("  GIO query: " + (" | ".join(qlines) if qlines else "(no result)"))
    if "Q-ASYNC" not in qtext:
        log("  WARNING: GIO async content-type query did not complete")
    return text + qtext


def send_checked(s, line: str, timeout: float = 60) -> bytes:
    """Send a raw command and require the guest's echo before continuing.

    TCG under host load occasionally drops the first byte of a burst after a
    large serial burst (an observed `spawn` arrived as `pawn`).  Raw sends do
    not wait for a prompt, so without this check the gate proceeds to a
    readiness wait on a command that never ran.  Retrying is safe for the
    background `spawn` and session `run` sends: neither has started if the
    exact command line was not echoed.
    """
    for attempt in range(3):
        if attempt:
            log(f"  serial echo lost; resending {line!r}")
        time.sleep(1.0 + 0.5 * attempt)
        s.serial.drain()
        s.serial.send(line)
        r = s.serial.read_until(line.encode(), timeout)
        if line.encode() in r:
            return r
    raise Fail(f"serial did not echo command: {line!r}")


def expect(blob: bytes, needle: bytes, label: str) -> None:
    if needle not in blob:
        raise Fail(f"{label}: missing {needle!r}\n"
                   + blob.decode("utf-8", "replace")[-8000:])


def fs_partition_lba(disk: str) -> tuple[int, int]:
    """Locate the type-0x99 FFS2 partition in the hybrid image's MBR."""
    with open(disk, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        e = mbr[446 + i * 16: 446 + (i + 1) * 16]
        if len(e) == 16 and e[4] == 0x99:
            return (int.from_bytes(e[8:12], "little"),
                    int.from_bytes(e[12:16], "little"))
    raise Fail("no type-0x99 FFS2 partition in " + disk)


def check_ffs2(disk: str, work: str) -> str:
    """Run the host FFS2 checker over the installed partition.

    The gate shuts the guest down through QMP, so this is also a check that
    the COW superblock ring leaves a clean, mountable generation after the
    package transactions and the session.
    """
    require(FSCK, "run make hostfs && make ffs2 (ffs2/bin/fsck.ffs2)")
    lba, sectors = fs_partition_lba(disk)
    raw = os.path.join(work, "post-gate-ffs2.img")
    r = subprocess.run(["dd", "if=" + disk, "of=" + raw, "bs=512",
                        "skip=" + str(lba), "count=" + str(sectors),
                        "status=none"], capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("cannot extract the FFS2 partition: " + r.stderr)
    r = subprocess.run([FSCK, "--check", "--image", raw],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("host fsck.ffs2 rejects the post-gate image:\n"
                   + (r.stdout + r.stderr)[-6000:])
    r2 = subprocess.run([HOSTFS, "--image", raw, "--check"],
                        capture_output=True, text=True)
    if r2.returncode != 0:
        raise Fail("hostfs --check rejects the post-gate image:\n"
                   + (r2.stdout + r2.stderr)[-6000:])
    return (r.stdout + r.stderr + r2.stdout + r2.stderr).strip()


def run_exit_code(blob: bytes, label: str) -> int:
    """Parse the kernel shell's `run: pid N exited (CODE)` line."""
    codes = re.findall(rb"run: pid \d+ exited \((\d+)\)", blob)
    if not codes:
        raise Fail(f"{label}: no `run: ... exited` status in the output")
    return int(codes[-1])


def crop(src: str, dst: str, x: int, y: int, w: int, h: int) -> bool:
    try:
        from PIL import Image  # type: ignore
    except Exception:  # noqa: BLE001 - optional evidence crop
        return False
    im = Image.open(src)
    im.crop((x, y, x + w, y + h)).save(dst)
    return True


def analyse(px, sw: int, sh: int, wx: int, wy: int, ww: int, wh: int) -> dict:
    """Count the gate's pixel assertions in the mapped window.

    The wallpaper asset (system/wallpapers/ferrum-gnome-wallpaper.jpg) is a
    red-dominant purple/orange image: every source pixel has r > 60,
    r > g + 20 and r > b + 5.  GNOME Shell's startup/no-wallpaper gradient is
    blue-grey (r < g < b).  Counting red-dominant pixels below the top bar is
    therefore a direct "the packaged wallpaper was painted" signature, not a
    proxy for any bright window content.
    """
    bar_dark = 0
    label = 0
    for y in range(wy, min(wy + 26, sh)):
        for x in range(wx, min(wx + 400, sw)):
            r, g, b = w.pixel(px, sw, x, y)
            if r < 60 and g < 60 and b < 60:
                bar_dark += 1
            if r > 200 and g > 200 and b > 200:
                label += 1
    # Half-resolution scan of the whole stage below the top bar.  This catches
    # the wallpaper wherever it is painted, instead of a single 400x100 strip.
    below_bright = 0
    below_red = 0
    below_sampled = 0
    for y in range(wy + 30, min(wy + wh, sh), 2):
        for x in range(wx, min(wx + ww, sw), 2):
            r, g, b = w.pixel(px, sw, x, y)
            below_sampled += 1
            if r > 60 or g > 60 or b > 60:
                below_bright += 1
            if r > 40 and r > g + 15 and r > b + 5:
                below_red += 1
    # Preserve the old strip metric in the report for comparison.
    band = 0
    for y in range(wy + 120, min(wy + 220, sh)):
        for x in range(wx, min(wx + 400, sw)):
            r, g, b = w.pixel(px, sw, x, y)
            if r > 60 or g > 60 or b > 60:
                band += 1
    palette = Counter()
    for y in range(0, sh, 8):
        for x in range(0, sw, 8):
            palette[w.pixel(px, sw, x, y)] += 1
    return {
        "scanout": [sw, sh],
        "window": [wx, wy, ww, wh],
        "bar_dark": bar_dark,
        "label_bright": label,
        "wallpaper": below_bright,
        "wallpaper_red": below_red,
        "wallpaper_fraction": round(below_red / max(1, below_sampled), 4),
        "wallpaper_band": band,
        "below_sampled": below_sampled,
        "palette": [[list(c), n] for c, n in palette.most_common(8)],
    }


def find_wayland_draws(blob: bytes) -> list[dict]:
    """Last native-compositor draws, with the buffer's corner colours."""
    out = []
    for m in re.finditer(
            rb"WAYLAND-DRAW[^\r\n]*?src0=0x([0-9a-fA-F]+) "
            rb"srcmid=0x([0-9a-fA-F]+)", blob):
        src0 = int(m.group(1), 16)
        srcmid = int(m.group(2), 16)
        out.append({
            "src0": f"#{src0:06x}",
            "srcmid": f"#{srcmid:06x}",
            "red_mid": ((srcmid >> 16) & 0xff) > 40 and
                       ((srcmid >> 16) & 0xff) >
                       ((srcmid >> 8) & 0xff) + 15 and
                       ((srcmid >> 16) & 0xff) > (srcmid & 0xff) + 5,
        })
    return out[-8:]


FATAL = [
    b"JS ERROR", b"Gjs-ERROR", b"** ERROR **", b"Trace/breakpoint trap",
    b"Segmentation fault", b"GNOME Shell already running",
]


def run_gate(image: str, keep: bool, evidence: str | None,
             accel: str, kernel_sha: str | None = None,
             kernel_size: int | None = None, installed: bool = False,
             verify: bool = False, session_foreground: bool = False,
             verify_timeout: int = 7200, probe_timerfd: bool = False,
             probe_wallpaper: bool = False, probe_only: bool = False,
             gpu_mode: str = "auto") -> int:
    if accel == "kvm":
        os.environ["FERRUM_QEMU_ACCEL"] = "kvm"
    elif accel == "tcg":
        os.environ.pop("FERRUM_QEMU_ACCEL", None)
    import virgl_host
    try:
        gpu, gpu_caps = virgl_host.pick(gpu_mode)
    except RuntimeError as exc:
        raise Fail(str(exc))
    log(f"  GPU mode: {gpu} ({gpu_caps.summary()})")
    if gpu == "2d":
        log(f"  GPU fallback: {gpu_caps.reason or 'disabled'}")
    s = w.Session(image, virtio=True, keep=keep, disk_if="virtio",
                  gpu="gl" if gpu == "gl" else "2d")
    report: dict = {
        "host": platform.node(),
        "date": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "accel": accel,
        "gpu_mode": gpu,
        "gpu_caps": gpu_caps.summary(),
        "gpu_reason": gpu_caps.reason,
        "mode": "installed" if installed else "fresh-install",
        "image": os.path.abspath(image),
        "image_sha256": sha256(image) if os.path.getsize(image) < (2 << 30) else None,
        "kernel_sha256": kernel_sha or sha256(KERNEL),
        "kernel_size": kernel_size if kernel_size is not None else os.path.getsize(KERNEL),
        "packages": json.load(open(PACKAGES_JSON, encoding="utf-8"))
                    if os.path.exists(PACKAGES_JSON) else {},
        "screenshots": [],
    }
    try:
        s.start()
        boot = prompt(s, 900)
        if b"FerrumOS" not in boot:
            raise Fail("kernel did not boot:\n"
                       + boot.decode("utf-8", "replace")[-4000:])
        log("  booted FerrumOS")
        if probe_timerfd:
            log("== timerfd readiness probe (kernel ABI diagnostic)")
            r = cmd(s, "linux /disk/bin/timerfd-probe", 300)
            text = r.decode("utf-8", "replace")
            report["timerfd_probe"] = [
                line for line in text.splitlines()
                if "TFD-PROBE" in line]
            for line in report["timerfd_probe"]:
                log("  " + line)
            if not any("TFD-PROBE RESULT=" in line
                       for line in report["timerfd_probe"]):
                raise Fail("timerfd probe produced no result:\n" + text[-4000:])
        r = cmd(s, "df /disk", 120)
        expect(r, b"/disk", "df /disk")
        log("  " + r.decode("utf-8", "replace").strip().replace("\n", " | "))
        if b"free" in r:
            nums = [int(v) for v in re.findall(rb"(\d+)\s*MB", r)]
            if nums and max(nums) < 900:
                raise Fail(f"not enough free space for the GNOME install: {nums}")

        if installed:
            log("== installed package database (no install in this boot)")
            r = cmd(s, "run /disk/bin/pkg list", 300)
            for want in (
                b"ferrum-de-runtime-1 0.1.1 files=70 deps=0",
                b"ferrum-de-runtime-2 0.1.1 files=71 deps=0",
                b"ferrum-session 0.1.1 files=4 deps=0",
            ):
                expect(r, want, "installed package db")
            m = re.search(rb"ferrum-gnome 46\.2 files=(\d+) deps=3", r)
            if not m:
                raise Fail("ferrum-gnome is not in the installed database:\n"
                           + r.decode("utf-8", "replace")[-4000:])
            report["installed_files"] = int(m.group(1))
            log("  PASS four packages restored from installed.db after boot "
                f"({report['installed_files']} GNOME files)")
        else:
            log("== register the local repository")
            r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 600)
            if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
                raise Fail("pkg repo add failed:\n"
                           + r.decode("utf-8", "replace")[-5000:])
            log("  PASS local .fpkg repository registered")

            installs = [
                ("ferrum-de-runtime-1", 3600),
                ("ferrum-de-runtime-2", 3600),
                ("ferrum-session", 1200),
            ]
            report["install_exit"] = {}
            for name, timeout in installs:
                log(f"== pkg install {name}")
                r = cmd(s, f"run /disk/bin/pkg install {name}", timeout)
                expect(r, f"pkg: installed {name}".encode(), f"{name} install")
                code = run_exit_code(r, f"{name} install")
                report["install_exit"][name] = code
                if code != 0:
                    raise Fail(f"{name} install exited {code}")
                log(f"  PASS {name} installed (exit {code})")
            log("== pkg install ferrum-gnome (FERRPKG2, resolves its dependencies)")
            r = cmd(s, "run /disk/bin/pkg install ferrum-gnome", 10800)
            expect(r, b"pkg: installed ferrum-gnome", "ferrum-gnome install")
            code = run_exit_code(r, "ferrum-gnome install")
            report["install_exit"]["ferrum-gnome"] = code
            if code != 0:
                raise Fail(f"ferrum-gnome install exited {code}")
            log(f"  PASS ferrum-gnome installed from the repository (exit {code})")
            # `pkg info` dumps the whole manifest over the serial console; on
            # TCG that output alone can exceed the command timeout.  The
            # sidecar records the authoritative file count, and `pkg list`
            # proves the installed database agrees without printing entries.
            sidecar = os.path.join(REPO, "ferrum-gnome-46.2-x86_64.meta.json")
            expected = 2665
            if os.path.exists(sidecar):
                with open(sidecar, encoding="utf-8") as f:
                    expected = len(json.load(f).get("files", []))
            report["installed_files"] = expected
            r = cmd(s, "run /disk/bin/pkg list", 300)
            want = f"ferrum-gnome 46.2 files={expected} deps=3".encode()
            expect(r, want, "installed package database after install")
            log(f"  PASS pkg list records {expected} GNOME files")

            # The four installs push thousands of dentries through the small
            # VFS node cache; an immediate `session list` in the same boot can
            # scan the descriptor directory before the new subtree is
            # visible (observed count=0 with dirs=4).  Reboot the guest and
            # verify the installed tree again from a fresh mount, exactly as
            # the DM will see it.
            log("== reboot the installed guest before the session checks")
            cmd(s, "sync", 300)
            s.serial.send("shutdown")
            time.sleep(1)
            deadline = time.time() + 120
            while time.time() < deadline:
                if s.proc and s.proc.poll() is not None:
                    break
                time.sleep(0.25)
            if not s.proc or s.proc.poll() is None:
                raise Fail("QEMU did not exit for the post-install reboot")
            keep_was = s.keep
            s.keep = True
            s.stop()
            s.keep = keep_was
            for sock in (s.serial_path, s.monitor_path, s.qmp_path):
                try:
                    os.unlink(sock)
                except FileNotFoundError:
                    pass
            s.start()
            boot = prompt(s, 900)
            if b"FerrumOS" not in boot:
                raise Fail("kernel did not boot after the post-install "
                           "reboot:\n" + boot.decode("utf-8", "replace")[-4000:])
            r = cmd(s, "run /disk/bin/pkg list", 300)
            expect(r, f"ferrum-gnome 46.2 files={expected} deps=3".encode(),
                   "installed package database after reboot")
            log("  PASS post-install reboot restores the package database")
        log("== session descriptor + parser")
        r = cmd(s, "run /disk/bin/session list --all --verbose", 600)
        text = r.decode("utf-8", "replace")
        if "SESSION id=gnome" not in text:
            raise Fail("gnome.desktop is not listed:\n" + text[-6000:])
        if "SESSION id=gnome name=\"GNOME\" type=wayland available=yes" not in text:
            raise Fail("gnome session is not available:\n" + text[-6000:])
        if "file=/disk/usr/share/wayland-sessions/gnome.desktop" not in text:
            raise Fail("gnome descriptor is not at the DM path:\n" + text[-6000:])
        if 'SESSION id=ferrum name="Ferrum Desktop" type=wayland ' \
                'available=yes' not in text:
            raise Fail("ferrum desktop session disappeared:\n" + text[-6000:])
        log("  PASS session list: gnome available at "
            "/disk/usr/share/wayland-sessions/gnome.desktop")

        if probe_wallpaper:
            report["wallpaper_probe"] = run_wallpaper_probe(s)
        else:
            log("  wallpaper GJS probe skipped (optional; QMP checks the "
                "actual painted pixels)")
        if probe_only:
            log("== probe-only: stop before the compositor/session")
            s.serial.send("shutdown")
            time.sleep(1)
            return 0

        log("== native host compositor")
        fb = " --fb" if gpu == "gl" else ""
        send_checked(s, "spawn /disk/bin/wayland-native --socket /run/wayland-0 "
                        "--width 1280 --height 800" + fb)
        r = s.serial.read_until(b"WAYLAND-READY", 600)
        expect(r, b"WAYLAND-READY", "native compositor")
        time.sleep(0.5)

        start = len(s.serial.all)
        log("== ferrum-session --session gnome")
        # Spawn by default: the session stays on the serial console, so a
        # foreground `run` would leave the kernel prompt unavailable and the
        # following gdbus check could never execute.  --session-foreground is
        # a diagnostic path: it still takes the QMP frame before the bus
        # check, but the bus helper cannot run until the session exits.
        session_cmd = ("run " if session_foreground else "spawn ") + \
            "/disk/bin/ferrum-session --session gnome --socket /run/wayland-0"
        send_checked(s, session_cmd)
        # The launcher allocates one writable runtime directory per login under
        # /tmp/ferrum-dm-session (the display manager does the same for its
        # sessions) and relays the session bus into it: /run/dbus is root-owned
        # for the system bus, so a desktop broker must not live there.  The
        # exact directory carries the login slot, so parse it instead of
        # hard-coding a path, and require the broker marker and the launcher's
        # own view to name the same socket.
        r = s.serial.read_until(b"SESSION-BUS-READY socket=", 300)
        expect(r, b"SESSION-START id=gnome", "session start")
        log("  PASS session start")
        expect(r, b"SESSION-BUS-READY socket=", "native session bus")
        # Read to the end of the marker's line: the prefix arrives before the
        # path bytes, so stopping at `socket=` would parse an empty string.
        r += s.serial.read_until(b"\n", 60)
        m = re.search(rb"SESSION-BUS-READY socket=(/\S+)\r?\n", r)
        if not m:
            raise Fail("SESSION-BUS-READY carried no socket path:\n"
                       + r.decode("utf-8", "replace")[-4000:])
        bus_socket = m.group(1)
        if not bus_socket.startswith(b"/tmp/ferrum-dm-session/"):
            raise Fail("session bus is not in the per-login runtime dir: "
                       + bus_socket.decode("utf-8", "replace"))
        report["session_bus_socket"] = bus_socket.decode("utf-8", "replace")
        log(f"  PASS native session bus ({report['session_bus_socket']})")
        for needle, label, timeout in (
            (b"GNOME-LAUNCH-GPU mode=", "GPU renderer selection", 300),
            (b"GNOME-LAUNCH session=gnome", "gnome-launch", 300),
            (b"GNOME-SESSION-BUS path=", "session bus connect", 300),
        ):
            r = s.serial.read_until(needle, timeout)
            expect(r, needle, label)
            if needle == b"GNOME-SESSION-BUS path=":
                r += s.serial.read_until(b"\n", 60)
                m = re.search(rb"GNOME-SESSION-BUS path=(/\S+)\r?\n", r)
                if not m:
                    raise Fail("GNOME-SESSION-BUS carried no path")
                if m.group(1) != bus_socket:
                    raise Fail(
                        "gnome-launch connected to a different bus: "
                        f"{m.group(1).decode()} != "
                        f"{bus_socket.decode()}")
            log(f"  PASS {label}")
        for needle, label, timeout in (
            (b"GNOME-SESSION-XWAYLAND", "outer Xwayland", 300),
            (b"GNOME-SESSION-WM-READY", "X11 redirect WM", 1200),
            (b"GNOME-SESSION-EGLPROBE-OK", "EGL probe", 1200),
            (b"GNOME-SESSION-SHELL pid=", "shell spawn", 300),
            (b"Running GNOME Shell", "GNOME Shell init", 1800),
            (b"WAYLAND-XWAYLAND-SURFACE", "Xwayland surface", 1800),
            (b"WAYLAND-MAP", "mapped toplevel", 1200),
            (b"GNOME Shell started", "GNOME Shell started", 1800),
        ):
            r = s.serial.read_until(needle, timeout)
            expect(r, needle, label)
            log(f"  PASS {label}")

        # Renderer evidence comes from the launcher selection and the EGL
        # Xlib probe Mutter's nested renderer uses.  A GPU boot must not fall
        # back to softpipe, and a 2D boot must say so.
        all_text = bytes(s.serial.all)
        m = re.search(rb"EGLPROBE-GL vendor=.*? renderer=(\S+)", all_text)
        renderer = m.group(1).decode("ascii", "replace") if m else "missing"
        report["renderer"] = renderer
        if gpu == "gl":
            if b"GNOME-LAUNCH-GPU mode=virtio-gpu renderer=virgl" not in all_text:
                raise Fail("GPU boot did not select the virtio-gpu renderer:\n" +
                           all_text[-8000:].decode("utf-8", "replace"))
            if renderer != "virgl":
                raise Fail(f"GPU boot EGL renderer={renderer}, want virgl:\n" +
                           all_text[-8000:].decode("utf-8", "replace"))
            log(f"  PASS GPU renderer evidence: launcher=virtio-gpu "
                f"eglprobe={renderer}")
        else:
            if b"GNOME-LAUNCH-GPU mode=softpipe" not in all_text:
                raise Fail("2D boot has no softpipe fallback marker:\n" +
                           all_text[-8000:].decode("utf-8", "replace"))
            if renderer not in ("softpipe", "swrast", "llvmpipe"):
                raise Fail(f"2D boot renderer={renderer}, want softpipe")
            log(f"  PASS 2D fallback renderer evidence: eglprobe={renderer}")

        all_text = bytes(s.serial.all)
        maps = re.findall(rb"WAYLAND-MAP client=\d+ surface=\d+ "
                          rb"x=(\d+) y=(\d+) w=(\d+) h=(\d+)", all_text)
        if maps:
            wx, wy, ww, wh = (int(v) for v in maps[-1])
        else:
            raise Fail("no WAYLAND-MAP rectangle for the GNOME toplevel")
        if ww < 400 or wh < 240:
            raise Fail(f"GNOME window too small: {ww}x{wh}+{wx}+{wy}")
        log(f"  GNOME stage window {ww}x{wh}+{wx}+{wy}")
        pid_m = re.findall(rb"GNOME-SESSION-SHELL pid=(\d+)", all_text)
        shell_pid = int(pid_m[-1]) if pid_m else None
        if shell_pid is None:
            raise Fail("no GNOME-SESSION-SHELL pid marker")

        all_text = bytes(s.serial.all)
        if b"GNOME-SESSION-DONE" in all_text[start:]:
            raise Fail("the GNOME shell exited before the pixel checks")

        fatal = [pat for pat in FATAL if pat in all_text[start:]]
        if fatal:
            pos = all_text.find(fatal[0], start)
            raise Fail(f"fatal shell error {fatal[0]!r}:\n"
                       + all_text[max(0, pos - 1000):pos + 3000].decode(
                           "utf-8", "replace"))

        # The stage maps before its background actor has necessarily painted;
        # the old single 4 s capture caught the startup gradient.  Poll the
        # real scanout until the packaged wallpaper signature appears, and
        # still fail if it never does.  Every attempt is recorded.
        ppm = os.path.join(BUILD, "gnome-pkg-session.ppm")
        first_ppm = os.path.join(BUILD, "gnome-pkg-first.ppm")
        first_saved = False
        attempts = []
        metrics = None
        sw = sh = 0
        px = b""
        t0 = time.time()
        for attempt in range(1, 61):
            s.qmp.screendump(ppm)
            sw, sh, px = w.read_ppm(ppm)
            metrics = analyse(px, sw, sh, wx, wy, ww, wh)
            attempts.append(metrics)
            if not first_saved:
                shutil.copyfile(ppm, first_ppm)
                first_saved = True
            log(f"  frame {attempt:02d} t={time.time() - t0:.1f}s: "
                f"bar={metrics['bar_dark']} label={metrics['label_bright']} "
                f"bright={metrics['wallpaper']} "
                f"red={metrics['wallpaper_red']} "
                f"band={metrics['wallpaper_band']}")
            # The overview's workspace preview also contains the wallpaper,
            # but only in a small rounded rectangle.  A real desktop frame is
            # red-dominant across the stage; require most of the sampled area
            # so the overview cannot satisfy the assertion.
            if (metrics["bar_dark"] >= 1000 and
                    metrics["label_bright"] >= 40 and
                    metrics["wallpaper_red"] >= 1000 and
                    metrics["wallpaper_fraction"] >= 0.60):
                break
            if attempt == 6:
                # GNOME starts in the overview when there is no window to
                # focus.  A key alone does not reach the nested stage if the
                # outer X11 window never took focus, so click the wallpaper
                # area first, then use Escape's documented overview exit.
                # The no-idle/no-lock keyfile keeps this from becoming a
                # lock-screen transition.
                log("  focusing the nested stage and leaving the overview")
                s.tablet(400, 400, 1280, 800)
                s.qmp.button(True)
                s.qmp.button(False)
                time.sleep(1)
                # The overview search entry can consume the first Escape.
                for _ in range(2):
                    s.qmp.key("esc")
                    time.sleep(0.6)
            if time.time() - t0 >= 120:
                break
            time.sleep(2)
        report["pixels"] = metrics
        report["capture_attempts"] = attempts
        report["capture_seconds"] = round(time.time() - t0, 1)
        png = os.path.join(BUILD, "gnome-pkg-session.png")
        w.save_png(ppm, png)
        first_png = os.path.join(BUILD, "gnome-pkg-first.png")
        w.save_png(first_ppm, first_png)
        for p in (ppm, png, first_ppm, first_png):
            report["screenshots"].append(p)
        win_png = os.path.join(BUILD, "gnome-pkg-window.png")
        if crop(png, win_png, wx, wy, ww, wh):
            report["screenshots"].append(win_png)
        draws = find_wayland_draws(bytes(s.serial.all))
        report["wayland_draws"] = draws
        if draws:
            log("  last WAYLAND-DRAW: " + ", ".join(
                f"{d['src0']}/{d['srcmid']}" for d in draws[-4:]))
        log("  frame colours: " + ", ".join(
            f"({c[0]},{c[1]},{c[2]}):{n}" for c, n in metrics["palette"][:8]))
        if metrics["bar_dark"] < 1000:
            raise Fail(f"no dark GNOME top bar ({metrics['bar_dark']} pixels)")
        if metrics["label_bright"] < 40:
            raise Fail(f"no bright Activities text ({metrics['label_bright']} pixels)")
        if (metrics["wallpaper_red"] < 1000 or
                metrics["wallpaper_fraction"] < 0.60):
            raise Fail(
                "the packaged wallpaper was not painted across the desktop "
                f"(red={metrics['wallpaper_red']} "
                f"fraction={metrics['wallpaper_fraction']} "
                f"bright={metrics['wallpaper']} "
                f"after {len(attempts)} captures / "
                f"{report['capture_seconds']} s; "
                f"last draws={report['wayland_draws'][-4:]})")
        log(f"  PASS QMP GNOME pixels: top-bar-dark={metrics['bar_dark']} "
            f"label-bright={metrics['label_bright']} "
            f"wallpaper-red={metrics['wallpaper_red']} "
            f"bright={metrics['wallpaper']} "
            f"after {len(attempts)} capture(s)")

        if session_foreground:
            now = bytes(s.serial.all)
            report["dbus_name_observed"] = (
                b"DBUSD-NAME request=org.gnome.Shell" in now)
            raise Fail("foreground diagnostic: mapped QMP captured; "
                       "the foreground session cannot accept the bus helper "
                       "or clean-logout command")

        # The session bus must own org.gnome.Shell.  gnome-launch supplies the
        # broker address for this helper exactly as it does for the shell.
        # This runs after the QMP capture: the mapped frame is evidence even
        # if a later bus helper is slow.
        names = cmd(s, "linux /disk/bin/gnome-launch --display :9 "
                       "/disk/bin/gdbus call --session "
                       "--dest org.freedesktop.DBus "
                       "--object-path /org/freedesktop/DBus "
                       "--method org.freedesktop.DBus.ListNames", 600)
        if b"org.gnome.Shell" not in names:
            raise Fail("org.gnome.Shell is not on the session bus:\n"
                       + names.decode("utf-8", "replace")[-4000:])
        log("  PASS org.gnome.Shell owns its session-bus name")

        log("== stop the shell and return to FerrumOS")
        send_checked(s, f"linux /disk/bin/ferrum-kill {shell_pid} 15", 30)
        r = s.serial.read_until(b"GNOME-SESSION-DONE", 600)
        expect(r, b"GNOME-SESSION-DONE", "session supervisor exit")
        r = s.serial.read_until(b"SESSION-DONE", 300)
        expect(r, b"SESSION-CLIENT-EXIT", "session client exit")
        time.sleep(0.5)
        prompt(s, 300)
        log("  PASS session exited and the shell prompt returned")

        # The full payload verify runs after the QMP capture: it is the
        # longest TCG step, and a timeout must not discard the mapped-frame
        # evidence.  It still covers every installed payload byte.
        if verify or not installed:
            log("== pkg verify ferrum-gnome (timed, after the session)")
            t0 = time.time()
            r = cmd(s, "run /disk/bin/pkg verify ferrum-gnome", verify_timeout)
            report["verify_seconds"] = round(time.time() - t0, 1)
            expect(r, b"pkg: verify OK", "pkg verify ferrum-gnome")
            code = run_exit_code(r, "pkg verify ferrum-gnome")
            report["verify_exit"] = code
            if code != 0:
                raise Fail(f"pkg verify exited {code}")
            log(f"  PASS pkg verify OK in {report['verify_seconds']} s "
                f"(exit {code}; every installed payload CRC-32C)")

        s.serial.send("shutdown")
        time.sleep(1)
        deadline = time.time() + 60
        while time.time() < deadline:
            if s.proc and s.proc.poll() is not None:
                break
            time.sleep(0.25)
        if s.proc and s.proc.poll() is not None:
            log("  PASS QEMU exited after shutdown")
        else:
            raise Fail("QEMU did not exit after shutdown")
        s.qmp = None

        log("== host fsck of the post-gate FFS2 partition")
        work = tempfile.mkdtemp(prefix="gnome-fsck-")
        try:
            out = check_ffs2(image, work)
        finally:
            shutil.rmtree(work, ignore_errors=True)
        report["fsck"] = "PASS"
        report["fsck_output"] = out[-2000:]
        log("  PASS host fsck.ffs2 and hostfs --check")
        report["result"] = "PASS"
        return 0
    finally:
        try:
            if s.serial is not None:
                with open(SERIAL_LOG, "wb") as f:
                    f.write(bytes(s.serial.all))
                report["serial_log"] = SERIAL_LOG
        except Exception:  # noqa: BLE001
            pass
        try:
            s.stop()
        except Exception:  # noqa: BLE001
            pass
        report["log"] = LOG
        report["result"] = "PASS" if report.get("result") == "PASS" else "FAIL"
        with open(REPORT, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2, sort_keys=True)
            f.write("\n")
        if evidence:
            os.makedirs(evidence, exist_ok=True)
            for name in ("gnome-pkg-session.png", "gnome-pkg-window.png"):
                src = os.path.join(BUILD, name)
                if os.path.exists(src):
                    shutil.copy2(src, os.path.join(evidence, name))
            for name in (REPORT, LOG, SERIAL_LOG):
                if os.path.exists(name):
                    shutil.copy2(name, os.path.join(evidence, os.path.basename(name)))
            with open(os.path.join(evidence, "RUN.txt"), "w", encoding="utf-8") as f:
                f.write("command: python3 tests/desktop/gnome_pkg_test.py --accel "
                        f"{accel} --gpu {gpu_mode}\n")
                f.write(f"host: {platform.node()}\n")
                f.write(f"kernel sha256: {report['kernel_sha256']}\n")
                f.write(f"image: {report['image']}\n")
                f.write(f"gpu mode: {gpu}\n")
                f.write(f"renderer: {report.get('renderer')}\n")
                f.write(f"gpu caps: {gpu_caps.summary()}\n")
            log(f"  evidence {evidence}")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--accel", choices=("auto", "kvm", "tcg"), default="auto")
    ap.add_argument("--image", default=None,
                    help="prepared disk image (skips package/base build)")
    ap.add_argument("--prebuilt-packages", default=None,
                    help="existing .fpkg repository to install")
    ap.add_argument("--evidence", default=None,
                    help="copy screenshots, log and report here")
    ap.add_argument("--rebuild", action="store_true")
    ap.add_argument("--prepare-only", action="store_true",
                    help="build the packages and pre-install image, then stop")
    ap.add_argument("--kernel-sha256", default=None,
                    help="recorded kernel hash when --image is external")
    ap.add_argument("--kernel-size", type=int, default=None,
                    help="recorded kernel size when --image is external")
    ap.add_argument("--installed", action="store_true",
                    help="boot an already-installed image: check installed.db, "
                         "the session descriptor and the session, no install")
    ap.add_argument("--verify", action="store_true",
                    help="timed pkg verify over the installed ferrum-gnome")
    ap.add_argument("--session-foreground", action="store_true",
                    help="diagnostic: run ferrum-session foreground (QMP is "
                         "captured before the bus helper, which then cannot run)")
    ap.add_argument("--verify-timeout", type=int, default=7200,
                    help="seconds allowed for the full pkg verify (default 7200)")
    ap.add_argument("--probe-timerfd", action="store_true",
                    help="run /disk/bin/timerfd-probe before the session")
    ap.add_argument("--probe-wallpaper", action="store_true",
                    help="run the GJS/GdkPixbuf wallpaper staging probe "
                         "(slow under TCG; the QMP frame is the gate)")
    ap.add_argument("--probe-only", action="store_true",
                    help="stop after the staging probes; no session/QMP")
    ap.add_argument("--gpu", choices=("auto", "require", "off"), default="off",
                    help="select virtio-gpu-gl + virgl when the host supports "
                         "it (auto), require it, or force the 2D fallback "
                         "(default; the nested X11 GPU pixmap path is not "
                         "verified, see tests/gpu/README.md)")
    args = ap.parse_args()
    if args.probe_only:
        args.probe_wallpaper = True
    if args.installed and not args.image:
        ap.error("--installed requires --image")

    open(LOG, "w").close()
    if args.accel == "auto":
        args.accel = "kvm" if os.access("/dev/kvm", os.R_OK) else "tcg"
    work = tempfile.mkdtemp(prefix="ferrum-gnome-pkg-")
    try:
        packages = os.path.abspath(args.prebuilt_packages or REPO)
        if args.image:
            image = os.path.abspath(args.image)
            require(image)
        else:
            log("== build guest tools")
            build_tools()
            log("== build .fpkg repository")
            if not args.prebuilt_packages:
                build_gnome_package(args.rebuild)
            build_packages(packages, args.rebuild and not args.prebuilt_packages)
            pkg_report = {}
            for name in package_names(packages):
                path = os.path.join(packages, name)
                report_pkg = {
                    "size": os.path.getsize(path),
                    "sha256": sha256(path),
                }
                side = path[:-5] + ".meta.json"
                if os.path.exists(side):
                    with open(side, encoding="utf-8") as f:
                        meta = json.load(f)
                    report_pkg["installed_size"] = meta.get("installed_size")
                    report_pkg["files"] = len(meta.get("files", []))
                    report_pkg["package_format"] = meta.get("package_format")
                pkg_report[name] = report_pkg
                log(f"  {name}: {report_pkg['size']} bytes "
                    f"sha256 {report_pkg['sha256']}")
            with open(PACKAGES_JSON, "w", encoding="utf-8") as f:
                json.dump(pkg_report, f, indent=2, sort_keys=True)
                f.write("\n")
            log("== prepare the pre-install BIOS image")
            image = build_base_image(work, packages, args.rebuild)
            if args.prepare_only:
                log(f"GNOME-PKG: PREPARED {image}")
                return 0
            # Boot a disposable copy: the package transactions and the
            # session must not dirty the reusable pre-install base image.
            run_image = os.path.join(work, "gate-disk.img")
            log(f"  copy {image} -> {run_image}")
            shutil.copyfile(image, run_image)
            image = run_image
        log(f"== boot {image} (accel {args.accel}"
            + (", installed" if args.installed else "") + ")")
        return run_gate(image, args.keep, args.evidence, args.accel,
                        args.kernel_sha256, args.kernel_size,
                        installed=args.installed, verify=args.verify,
                        session_foreground=args.session_foreground,
                        verify_timeout=args.verify_timeout,
                        probe_timerfd=args.probe_timerfd,
                        probe_wallpaper=args.probe_wallpaper,
                        probe_only=args.probe_only, gpu_mode=args.gpu)
    except Fail as exc:
        log(f"GNOME-PKG: FAIL: {exc}")
        return 1
    finally:
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
