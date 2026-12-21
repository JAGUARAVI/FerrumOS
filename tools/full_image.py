#!/usr/bin/env python3
"""Build the FerrumOS all-in-one full desktop image.

The full image starts from the shipped base FerrumFS2 image and overlays:

  * the combined desktop + Firefox FFS2 payload (Firefox bundle, NSS profile,
    fonts, XKB/MIME/gconv data, native compositor and desktop, FFmpeg DSOs);
  * every real desktop session package (GNOME Shell 46, Plasma 5.27, Hyprland
    0.42, Sway/GTK, SDDM/GDM, QuickShell 0.3.2 + end-4/illogical-impulse);
  * the Mesa softpipe/virgl runtime and the remaining host-library closure.

The package payloads are extracted host-side with the same `.fpkg` decoder
the `--stage` development fallbacks use.  The guest boot flag `/etc/sddm.enabled`
from the `ferrum-sddm` package makes the kernel shell start the SDDM-class
greeter at boot, with every installed session selectable there.  The normal
`build/ferrum-bios.img` / `build/ferrum-uefi.img` test images stay lean and
text-console-first; this tool writes separate `build/ferrum-full-*.img`
assets for the release.

Usage:
    python3 tools/full_image.py
    python3 tools/full_image.py --reuse-staging
"""
from __future__ import annotations

import argparse
import glob
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BUILD = os.path.join(ROOT, "build")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2 = os.path.join(ROOT, "ffs2", "target", "release")
FFS2_MKFS = os.path.join(FFS2, "ffs2-mkfs")
FFS2_READ = os.path.join(FFS2, "ffs2-read")
FFS2_WRITE = os.path.join(FFS2, "ffs2-write")
FFS2_FSCK = os.path.join(FFS2, "ffs2-fsck")
MKDISK = os.path.join(ROOT, "tools", "mkdisk.py")
FIX_LAYOUT = os.path.join(ROOT, "tests", "net", "fix_layout.py")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
KERNEL = os.path.join(BUILD, "kernel.bin")
ESP = os.path.join(BUILD, "efi-fat.img")

# Combined-image /etc files that would replace the base auth seed.  The base
# FFS2 carries /etc/passwd, /etc/group and /etc/hostname; the disposable
# Firefox image only carries root/root/ferrum.
SKIP_COMBINED = {"/etc/passwd", "/etc/group", "/etc/hostname"}


def die(msg: str) -> "NoReturn":
    print(f"full-image: error: {msg}", file=sys.stderr)
    sys.exit(1)


def run(cmd: list[str], *, input_text: str | None = None,
        capture: bool = True) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, input=input_text, text=True,
                       capture_output=capture)
    if r.returncode != 0:
        sys.stderr.write((r.stdout or "")[-4000:])
        sys.stderr.write((r.stderr or "")[-4000:])
        die(f"command failed ({r.returncode}): {' '.join(cmd)}")
    return r


def extract_partition(image: str, out: str) -> None:
    """Extract the MBR type-0x99 FFS2 partition out of a hybrid image."""
    import struct
    with open(image, "rb") as f:
        mbr = f.read(512)
    lba = length = None
    for i in range(4):
        off = 446 + 16 * i
        if mbr[off + 4] == 0x99:
            lba, length = struct.unpack_from("<II", mbr, off + 8)
            break
    if lba is None:
        die(f"{image}: no MBR type-0x99 FFS2 partition")
    with open(image, "rb") as src, open(out, "wb") as dst:
        src.seek(lba * 512)
        left = length * 512
        zero = b"\0" * (1 << 20)
        while left > 0:
            chunk = src.read(min(1 << 20, left))
            if not chunk:
                break
            left -= len(chunk)
            if chunk == zero[:len(chunk)]:
                dst.seek(len(chunk), os.SEEK_CUR)
            else:
                dst.write(chunk)
        dst.truncate(length * 512)


def mode_of(image: str, path: str) -> int:
    r = run([FFS2_READ, "--image", image, "stat", path])
    m = re.search(r"mode=0o([0-7]+)", r.stdout)
    if not m:
        die(f"cannot read mode of {path} in {image}")
    return int(m.group(1), 8) & 0o7777


def extract_ffs2(image: str, staging: str, skip: set[str] | None = None,
                 label: str = "") -> int:
    """Extract every file from a raw FFS2 image into `staging` with modes."""
    skip = skip or set()
    r = run([HOSTFS, "--image", image])
    files = 0
    dirs = 0
    for line in r.stdout.splitlines():
        if line.startswith("d "):
            path = line[2:].split(" (inode", 1)[0].rstrip("/")
            if not path or path in skip:
                continue
            os.makedirs(staging + path, exist_ok=True)
            dirs += 1
        elif line.startswith("f "):
            path = line[2:].split(" (inode", 1)[0]
            if path in skip:
                continue
            dest = staging + path
            os.makedirs(os.path.dirname(dest), exist_ok=True)
            tmp = dest + ".fulltmp"
            run([HOSTFS, "--image", image, "--get", path, tmp])
            os.chmod(tmp, mode_of(image, path))
            os.replace(tmp, dest)
            files += 1
    print(f"full-image: extracted {label or image}: {files} files, {dirs} dirs",
          flush=True)
    return files


def overlay_packages(root: str, package_dirs: list[str]) -> None:
    sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
    import fpkg_extract
    pkgs: list[str] = []
    for d in package_dirs:
        pkgs += sorted(glob.glob(os.path.join(d, "*.fpkg")))
    if not pkgs:
        die("no .fpkg packages found in " + ", ".join(package_dirs))
    # Extraction order is the ownership priority.  QuickShell carries an
    # unpatched host libc.so.6 in ferrum-system-runtime; extracting it first
    # lets the DE runtime's patched libc (needed by Xwayland popen /tmp/sh)
    # win, and within the DE repository the alphabetical order leaves
    # ferrum-hyprland's BusyBox /bin/sh in place over GNOME's dash copy.
    for pkg in pkgs:
        fpkg_extract.extract(pkg, root)
    print(f"full-image: overlaid {len(pkgs)} packages", flush=True)


def stage_x11_helpers(root: str) -> None:
    """Install the X11 session fixtures and the shell dash it expects.

    `ferrum-x11.desktop` launches `/disk/bin/x11-launch`, which in turn starts
    the packaged Xwayland and `/disk/bin/x11-wm` + `/disk/bin/x11-probe`.  The
    X11 gate compiles these host-side, so the full image does the same instead
    of leaving an available-looking descriptor whose helpers are absent.
    It also needs `/disk/bin/dash` (copied to `/tmp/sh` before Xwayland).
    """
    src_dir = os.path.join(ROOT, "tests", "x11")
    out_dir = os.path.join(BUILD, "full-x11")
    os.makedirs(out_dir, exist_ok=True)
    fixtures = (
        ("x11-launch", "x11_launch.c", ["-static", "-O2", "-no-pie"]),
        ("x11-wm", "x11_wm.c", ["-O2", "-lX11", "-lXcomposite"]),
        ("x11-probe", "x11_probe.c", ["-O2", "-lX11"]),
    )
    for name, src, flags in fixtures:
        out = os.path.join(out_dir, name)
        srcpath = os.path.join(src_dir, src)
        if (not os.path.exists(out)
                or os.path.getmtime(out) < os.path.getmtime(srcpath)):
            r = subprocess.run(
                ["gcc", "-Wall", "-Wextra", "-o", out, srcpath, *flags],
                capture_output=True, text=True)
            if r.returncode != 0:
                die(f"build {name}: {r.stdout}{r.stderr}")
        dst = os.path.join(root, "bin", name)
        os.makedirs(os.path.dirname(dst), exist_ok=True)
        shutil.copy2(out, dst)
        os.chmod(dst, 0o755)
    dash = "/usr/bin/dash"
    if os.path.exists(dash):
        dst = os.path.join(root, "bin", "dash")
        shutil.copy2(dash, dst)
        os.chmod(dst, 0o755)
    else:
        die("host /usr/bin/dash is required by the X11 session")
    for rel in ("bin/Xwayland", "bin/xkbcomp", "bin/x11-launch",
                "bin/x11-wm", "bin/x11-probe", "bin/dash"):
        if not os.path.exists(os.path.join(root, rel)):
            die(f"X11 session staging is missing /{rel}")
    print("full-image: staged X11 session helpers (x11-launch/wm/probe + dash)",
          flush=True)


def overlay_mesa(root: str, mesa_build: str) -> None:
    os.environ.setdefault(
        "FERRUM_LAYER_SHELL_XML",
        "/home/ubuntu/ferrum-worktrees/hyprland-full/build/hyprland-src/"
        "Hyprland-0.42.0/protocols/wlr-layer-shell-unstable-v1.xml")
    sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
    import de_hyprland_test as d
    d.MESA = mesa_build
    count = 0
    for src, dst in d.mesa_image_files():
        rel = dst[len("/disk/"):] if dst.startswith("/disk/") else dst.lstrip("/")
        out = os.path.join(root, rel)
        os.makedirs(os.path.dirname(out), exist_ok=True)
        shutil.copy2(src, out)
        count += 1
    print(f"full-image: overlaid {count} Mesa runtime files", flush=True)


def sanitize_accounts(root: str) -> None:
    """Hide the auth-test fixture accounts from the release login manager.

    The base test image keeps expired/pwexpired/blocked/newuser so the auth
    and PAM gates can exercise those states.  A user-facing full image should
    present only the real root and ferrum accounts in SDDM.
    """
    fixtures = {"expired", "pwexpired", "blocked", "newuser", "desktop2"}
    for rel in ("etc/passwd", "etc/group", "etc/shadow"):
        path = os.path.join(root, rel)
        if not os.path.isfile(path):
            continue
        with open(path, encoding="ascii") as f:
            lines = f.read().splitlines()
        kept = [ln for ln in lines
                if not ln or ln.split(":", 1)[0] not in fixtures]
        with open(path, "w", encoding="ascii") as f:
            f.write("\n".join(kept) + "\n")
    print("full-image: removed auth-test fixture accounts from release /etc",
          flush=True)


def write_ffs2(root: str, out: str, size_mb: int) -> None:
    if os.path.exists(out):
        os.unlink(out)
    print(f"full-image: mkfs.ffs2 {size_mb} MiB -> {out}", flush=True)
    run([FFS2_MKFS, "--size-mb", str(size_mb), "--label", "FERRUM",
         "--out", out])
    # ffs2-mkfs seeds a small fixture tree (hello.txt/data.bin/sub); the full
    # desktop image is a product image, so drop those sample entries.
    for probe_cmd, line in (("stat", "unlink /hello.txt"),
                            ("stat", "unlink /data.bin"),
                            ("stat", "rmdir /sub")):
        path = "/" + line.split()[1]
        if subprocess.run([FFS2_READ, "--image", out, "stat", path],
                          capture_output=True).returncode == 0:
            run([FFS2_WRITE, "--image", out, "--quiet"],
                input_text=line + "\n")
    put_list = out + ".put-list"
    files = 0
    dirs: set[str] = set()
    file_dirs: set[str] = set()
    with open(put_list, "w", encoding="utf-8") as f:
        for base, dirnames, names in os.walk(root):
            dirnames.sort()
            rel_dir = os.path.relpath(base, root)
            if rel_dir == ".":
                rel_dir = ""
            if rel_dir:
                dirs.add("/" + rel_dir.replace(os.sep, "/"))
            for name in sorted(names):
                host = os.path.join(base, name)
                rel = os.path.relpath(host, root).replace(os.sep, "/")
                f.write(f"{host}\t/{rel}\n")
                files += 1
                d = os.path.dirname(rel)
                while d:
                    file_dirs.add("/" + d.replace(os.sep, "/"))
                    d = os.path.dirname(d)
    print(f"full-image: injecting {files} files via hostfs --put-list",
          flush=True)
    r = run([HOSTFS, "--image", out, "--put-list", put_list])
    os.unlink(put_list)
    # hostfs creates parent directories only for files; recreate truly empty
    # directories (and their empty ancestor chains) with ffs2-write.
    empty_dirs = sorted((d for d in dirs if d not in file_dirs),
                        key=lambda p: (p.count("/"), p))
    # ffs2-mkfs ships a default /sub directory (and data.bin/hello.txt)
    # before any user payload, so skip any empty directory the image already
    # has instead of turning mkdir into EEXIST.
    lines = []
    for d in empty_dirs:
        if d == "/":
            continue
        probe = subprocess.run([FFS2_READ, "--image", out, "stat", d],
                               capture_output=True, text=True)
        if probe.returncode != 0:
            lines.append(f"mkdir {d}")
    if lines:
        run([FFS2_WRITE, "--image", out, "--quiet"],
            input_text="\n".join(lines) + "\n")
    r = run([FFS2_FSCK, "--check", "--image", out])
    print("full-image: fsck --check OK", flush=True)
    statfs = run([FFS2_READ, "--image", out, "statfs"]).stdout.strip()
    print("full-image: " + statfs.replace("\n", " | "), flush=True)


def build_disk(fs_img: str, out: str, size_mb: int) -> None:
    for p in (STAGE1, STAGE2, KERNEL, ESP, fs_img):
        if not os.path.isfile(p):
            die(f"missing {p}")
    if os.path.exists(out):
        os.unlink(out)
    run([sys.executable, MKDISK, "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--efi", ESP, "--fs", fs_img, "--out", out,
         "--size-mb", str(size_mb)])
    run([sys.executable, FIX_LAYOUT, "--image", out, "--kernel", KERNEL,
         "--esp", ESP, "--size-mb", str(size_mb)])
    r = run([os.path.join(ROOT, "tools", "verify_image.sh"), out, KERNEL, ESP])
    print(r.stdout.strip().splitlines()[-1], flush=True)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--base-fs", default=os.path.join(BUILD, "ffs2.img"))
    ap.add_argument("--combined-image",
                    default=os.path.join(BUILD, "ferrum-desktop-firefox.img"))
    ap.add_argument("--de-packages", default=os.path.join(BUILD, "packages"))
    ap.add_argument("--qs-packages",
                    default=os.path.join(BUILD, "quickshell-packages"))
    ap.add_argument("--mesa", default=os.path.join(BUILD, "mesa-host"))
    ap.add_argument("--staging", default=os.path.join(BUILD, "full-root"))
    ap.add_argument("--out-fs", default=os.path.join(BUILD, "ffs2-full.img"))
    ap.add_argument("--out-bios",
                    default=os.path.join(BUILD, "ferrum-full-bios.img"))
    ap.add_argument("--out-uefi",
                    default=os.path.join(BUILD, "ferrum-full-uefi.img"))
    ap.add_argument("--size-mb", type=int, default=2048)
    ap.add_argument("--disk-mb", type=int, default=None)
    ap.add_argument("--reuse-staging", action="store_true")
    ap.add_argument("--skip-fsck", action="store_true")
    a = ap.parse_args()

    for p, why in ((a.base_fs, "run make"),
                   (a.combined_image,
                    "run window_image.ensure_image(with_desktop=True)"),
                   (a.de_packages, "run tests/desktop/de_packages.py --hyprland --gnome"),
                   (a.qs_packages, "run tests/desktop/quickshell_pkg.py"),
                   (a.mesa, "stage Mesa via tests/desktop/hyprland/build.sh")):
        if not os.path.exists(p):
            die(f"missing {p} ({why})")

    staging = os.path.abspath(a.staging)
    root = os.path.join(staging, "root")
    if a.reuse_staging and os.path.isdir(root):
        print(f"full-image: reusing staging {root}", flush=True)
    else:
        if os.path.isdir(staging):
            shutil.rmtree(staging)
        os.makedirs(root)
        extract_ffs2(a.base_fs, root, label="base FFS2")
        combined_fs = os.path.join(staging, "combined-ffs2.img")
        extract_partition(a.combined_image, combined_fs)
        extract_ffs2(combined_fs, root, skip=SKIP_COMBINED,
                     label="combined desktop+Firefox FFS2")
        os.unlink(combined_fs)
        # The base image owns FerrumOS's native libpam.so.0 (the PAM ABI used
        # by native sddm/dm-auth).  Host packages such as QuickShell link the
        # glibc libpam; keep that copy under lib/host and restore the native
        # library if an older package still writes to lib/libpam.so.0.
        native_pam = os.path.join(root, "lib", "libpam.so.0")
        saved_pam = None
        if os.path.isfile(native_pam):
            saved_pam = os.path.join(staging, "native-libpam.so.0")
            shutil.copy2(native_pam, saved_pam)
        overlay_packages(root, [a.qs_packages, a.de_packages])
        if saved_pam:
            cur_pam = os.path.join(root, "lib", "libpam.so.0")
            if (os.path.isfile(cur_pam)
                    and open(cur_pam, "rb").read() != open(saved_pam, "rb").read()):
                host_pam = os.path.join(root, "lib", "host", "libpam.so.0")
                if not os.path.exists(host_pam):
                    os.makedirs(os.path.dirname(host_pam), exist_ok=True)
                    shutil.copy2(cur_pam, host_pam)
            shutil.copy2(saved_pam, native_pam)
        overlay_mesa(root, a.mesa)

    stage_x11_helpers(root)
    # Weston 13 is not shipped in the full image: its wl_shm_pool.resize
    # calls mremap on MAP_SHARED memfd pages, which the Linux ABI rejects.
    # Drop the stale descriptor so SDDM never offers a session whose
    # compositor is absent.
    weston_desc = os.path.join(root, "usr", "share", "wayland-sessions",
                               "weston.desktop")
    if os.path.exists(weston_desc):
        os.unlink(weston_desc)
    # Always use the current build's native session launcher: the release
    # image can be built from a base FFS2 that predates a session.rs fix.
    built_session = os.path.join(BUILD, "user", "session.elf")
    if not os.path.isfile(built_session):
        die(f"missing {built_session}; run make")
    shutil.copy2(built_session, os.path.join(root, "bin", "session"))
    os.chmod(os.path.join(root, "bin", "session"), 0o755)
    sanitize_accounts(root)

    # SDDM is the selected boot greeter; GDM is installed as an alternate
    # package but must not compete for the boot seat.
    gdm_flag = os.path.join(root, "etc", "gdm.enabled")
    if os.path.exists(gdm_flag):
        os.unlink(gdm_flag)
    sddm_flag = os.path.join(root, "etc", "sddm.enabled")
    if not os.path.exists(sddm_flag):
        die("ferrum-sddm did not install /etc/sddm.enabled")
    for rel in ("usr/share/wayland-sessions/ferrum.desktop",
                "usr/share/wayland-sessions/hyprland.desktop",
                "usr/share/wayland-sessions/sway.desktop",
                "usr/share/wayland-sessions/gnome.desktop",
                "usr/share/wayland-sessions/plasma.desktop",
                "usr/share/wayland-sessions/end4.desktop",
                "bin/sddm", "bin/sddm-greeter", "bin/ferrum-session",
                "bin/ferrum-desktop", "bin/wayland-native", "bin/Hyprland",
                "bin/quickshell", "bin/plasma-launch",
                "bin/x11-launch", "bin/x11-wm", "bin/x11-probe", "bin/dash",
                "firefox/firefox-bin", "lib/libavcodec.so.61",
                "lib/libgallium-25.2.8-0ubuntu0.24.04.5.so"):
        if not os.path.exists(os.path.join(root, rel)):
            die(f"full staging is missing required file /{rel}")
    print("full-image: sessions + SDDM boot flag present", flush=True)

    write_ffs2(root, a.out_fs, a.size_mb)
    if a.skip_fsck:
        pass
    # Match the shipped 512 MiB / 384 MiB base layout: keep a ~64 MiB tail
    # after the FFS2 partition so fix_layout can relocate the kernel past the
    # data partition when the kernel is larger than the 128..2048 LBA slot.
    disk_mb = a.disk_mb or (66 + a.size_mb + 64)
    build_disk(a.out_fs, a.out_bios, disk_mb)
    shutil.copyfile(a.out_bios, a.out_uefi)
    print(f"full-image: wrote {a.out_bios} and {a.out_uefi} "
          f"({disk_mb} MiB)", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
