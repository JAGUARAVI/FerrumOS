#!/usr/bin/env python3
"""Build the 2 GiB FerrumOS image with the Firefox bundle.

Layout (2 GiB sparse hybrid image):
    LBA 0        MBR + stage1
    LBA 1..64    stage2
    LBA 128      kernel flat binary
    LBA 2048     64 MiB FAT32 ESP (UEFI, optional)
    LBA 135168   1.5 GiB FerrumFS partition (type 0x99)

The FerrumFS partition holds:
    /firefox/**   the real Mozilla Firefox Linux x86_64 bundle
    /lib/**       the host shared-library closure of libxul.so, flat
    /lib64/ld-linux-x86-64.so.2
    /etc/fonts/** minimal fontconfig (optional)
    /etc/passwd, /etc/group

`hostfs` injects one file per process because that is its existing CLI.  The
disk image is built by tools/mkdisk.py; fix_layout.py is not run for the
Firefox image because the ESP is optional and the FerrumFS partition is far
past any kernel growth.

Usage:
    python3 compat/firefox/make_image.py
    python3 compat/firefox/make_image.py --bundle compat/firefox/cache/firefox
"""
from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
STAGE = os.path.join(ROOT, "compat", "firefox", "stage")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
DEFAULT_OUT = os.path.join(BUILD, "firefox-bios.img")
FS_LBA = 135168


def build_hostfs() -> str:
    if os.path.exists(HOSTFS):
        return HOSTFS
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env)
    return HOSTFS


def walk_files(root: str):
    for dirpath, _dirnames, filenames in os.walk(root):
        for name in filenames:
            host = os.path.join(dirpath, name)
            if os.path.islink(host):
                # Resolve symlinks (Firefox bundle has none today; libs may).
                host = os.path.realpath(host)
            rel = os.path.relpath(host if not os.path.islink(os.path.join(dirpath, name))
                                  else os.path.join(dirpath, name), root)
            yield host, rel


def inject(hostfs: str, image: str, src: str, guest: str) -> None:
    p = subprocess.run([hostfs, "--image", image, "--put", src, guest],
                       capture_output=True, text=True)
    if p.returncode != 0:
        raise SystemExit(f"hostfs put {guest} failed:\n{p.stdout}\n{p.stderr}")


def relocate_kernel(image: str, kernel_path: str) -> None:
    """Move the flat kernel after the FerrumFS partition and fix the header.

    The 16 MiB kernel link address means the header's load field must stay
    `0x01000000`.  `tools/mkdisk.py` writes the ESP at LBA 2048, which a
    2 MiB kernel overruns, so the kernel lives after the last partition and
    the stage2 header points there.  The FerrumFS/ESP partition entries are
    left exactly as mkdisk wrote them.
    """
    import struct
    data = open(kernel_path, "rb").read()
    total = os.path.getsize(image) // 512
    with open(image, "r+b") as f:
        f.seek(446)
        mbr = f.read(64)
        fs_end = 0
        for i in range(4):
            e = mbr[16 * i:16 * (i + 1)]
            if len(e) == 16 and e[4] == 0x99:
                plba, plen = struct.unpack_from("<II", e, 8)
                fs_end = max(fs_end, plba + plen)
        lba = max(((fs_end + 2047) // 2048) * 2048, 2048)
        slot = 64 * 1024 * 1024 // 512  # 64 MiB growth room
        if lba + slot > total:
            slot = total - lba
        need = (len(data) + 511) // 512
        if need > slot:
            raise SystemExit(
                f"make_image: kernel {need} sectors does not fit the {slot}-sector tail")
        f.seek(lba * 512)
        f.write(data)
        f.seek(512 + 0x1F00)
        f.write(struct.pack("<8I", 0x4E52454B, lba, need, 0x01000000, 0, 0, 0, 0))
        # Also update the ESP's kernel copy when the image carries one.
        f.flush()
        os.fsync(f.fileno())
    print(f"make_image: kernel at LBA {lba}, load 0x1000000, {need} sectors "
          f"(slot {slot})")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bundle", default=os.path.join(ROOT, "compat", "firefox", "cache", "firefox"))
    ap.add_argument("--libdir", default=os.path.join(STAGE, "lib"))
    ap.add_argument("--ld", default=os.path.join(STAGE, "lib64", "ld-linux-x86-64.so.2"))
    ap.add_argument("--out", default=DEFAULT_OUT)
    ap.add_argument("--disk-mb", type=int, default=2048)
    ap.add_argument("--fs-mb", type=int, default=1536)
    ap.add_argument("--no-esp", action="store_true")
    ap.add_argument("--keep-fs", action="store_true")
    ap.add_argument("--profile", default=os.path.join(STAGE, "profile"),
                    help="staged profile tree (stage-profile.py)")
    ap.add_argument("--allow-no-nss", action="store_true",
                    help="accept a text-only profile (no cert9.db/key4.db/"
                         "pkcs11.txt); the default requires the real NSS DB")
    ap.add_argument("--page", default=os.path.join(ROOT, "tests", "firefox", "page.html"),
                    help="local HTML page injected as /firefox-test.html")
    ap.add_argument("--font", default=None,
                    help="optional host TTF injected as /fonts/DejaVuSans.ttf")
    ap.add_argument("--extra", action="append", default=[],
                    help="HOST:GUEST extra file to inject (repeatable)")
    a = ap.parse_args()

    for need in (os.path.join(BUILD, "stage1.bin"), os.path.join(BUILD, "stage2.bin"),
                 os.path.join(BUILD, "kernel.bin")):
        if not os.path.exists(need):
            print(f"make_image: missing {need}; run make kernel bios", file=sys.stderr)
            return 2
    if not os.path.isfile(os.path.join(a.bundle, "firefox-bin")):
        print(f"make_image: no Firefox bundle at {a.bundle}; run compat/firefox/fetch.sh",
              file=sys.stderr)
        return 2
    if not os.path.isfile(a.ld):
        print(f"make_image: no ld-linux at {a.ld}; run compat/firefox/stage-libs.py",
              file=sys.stderr)
        return 2
    if not os.path.isdir(a.profile):
        print(f"make_image: no staged profile at {a.profile}; "
              "run python3 compat/firefox/stage-profile.py", file=sys.stderr)
        return 2
    if not os.path.isfile(a.page):
        print(f"make_image: no local test page at {a.page}", file=sys.stderr)
        return 2
    nss_files = ("cert9.db", "key4.db", "pkcs11.txt")
    have_nss = [os.path.isfile(os.path.join(a.profile, "default", n)) for n in nss_files]
    if not all(have_nss) and not a.allow_no_nss:
        print(f"make_image: profile at {a.profile} lacks the NSS SQL store "
              f"{nss_files}; run python3 compat/firefox/stage-profile.py "
              f"(host certutil required) or pass --allow-no-nss",
              file=sys.stderr)
        return 2

    # Keep the UEFI ESP's \kernel.bin in sync with build/kernel.bin.  mkdisk
    # writes a BIOS kernel copy at LBA 128 that a >960 KiB kernel overlaps,
    # while the UEFI loader always reads the FAT file.  Refreshing it here
    # makes one hybrid image boot both firmware paths.
    esp = os.path.join(BUILD, "efi-fat.img")
    if not a.no_esp and os.path.exists(esp):
        try:
            subprocess.run(["mcopy", "-o", "-i", esp,
                            os.path.join(BUILD, "kernel.bin"), "::/kernel.bin"],
                           check=True, capture_output=True)
            print("make_image: refreshed ESP /kernel.bin")
        except (OSError, subprocess.CalledProcessError) as e:
            print(f"make_image: WARNING: could not refresh ESP kernel: {e}",
                  file=sys.stderr)

    hostfs = build_hostfs()
    os.makedirs(BUILD, exist_ok=True)
    fs = os.path.join(BUILD, "firefox-ferrumfs.img")
    print(f"make_image: formatting {a.fs_mb} MiB FerrumFS at {fs}")
    subprocess.run([sys.executable, os.path.join(ROOT, "tools", "mkfs.py"),
                    fs, "--size-mb", str(a.fs_mb), "--created-mtime", "0"], check=True)

    n = 0
    total = 0
    for host, rel in walk_files(a.bundle):
        guest = "/firefox/" + rel.replace(os.sep, "/")
        inject(hostfs, fs, host, guest)
        total += os.path.getsize(host)
        n += 1
    print(f"make_image: injected Firefox bundle ({n} files, {total / 1048576:.1f} MiB)")

    nlib = 0
    for name in sorted(os.listdir(a.libdir)):
        path = os.path.join(a.libdir, name)
        if not os.path.isfile(path):
            continue
        inject(hostfs, fs, path, "/lib/" + name)
        nlib += 1
    inject(hostfs, fs, a.ld, "/lib64/ld-linux-x86-64.so.2")
    print(f"make_image: injected {nlib} system libraries + ld-linux")

    # Writable M1 profile: text prefs plus the real NSS SQL store generated by
    # stage-profile.py (empty-password cert9.db/key4.db/pkcs11.txt, host CA
    # bundle and explicit C,, trust policy).  The DB is not synthesized here;
    # its SHA-256 and root count are in default/nss-policy.json.
    np = 0
    for host, rel in walk_files(a.profile):
        inject(hostfs, fs, host, "/firefox-profile/" + rel.replace(os.sep, "/"))
        np += 1
    print(f"make_image: injected profile ({np} files, "
          f"{'NSS store' if all(have_nss) else 'text-only'}) at /firefox-profile")

    inject(hostfs, fs, a.page, "/firefox-test.html")
    print("make_image: injected local test page /firefox-test.html")

    font = a.font
    if font is None:
        for candidate in ("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                          "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"):
            if os.path.isfile(candidate):
                font = candidate
                break
    have_font = bool(font and os.path.isfile(font))
    if have_font:
        inject(hostfs, fs, font, "/fonts/DejaVuSans.ttf")
        print(f"make_image: injected font {font} -> /fonts/DejaVuSans.ttf")
    else:
        print("make_image: no host DejaVu font; page text may not render",
              file=sys.stderr)

    # A tiny /etc on the FerrumFS partition.  The Linux ABI maps /etc to
    # /disk/etc when the in-memory VFS has no entry (see linux.rs).
    etc = {
        "passwd": b"root:x:0:0:root:/tmp:/bin/sh\n",
        "group": b"root:x:0:\n",
        "hostname": b"ferrum\n",
        "nsswitch.conf": b"hosts: files dns\npasswd: files\ngroup: files\n",
        "resolv.conf": b"nameserver 10.0.2.3\n",
        # Fontconfig needs an explicit config; the bundle ships
        # TwemojiMozilla.ttf but no fontconfig database.  The kernel passes
        # FONTCONFIG_FILE=/disk/etc/fonts.conf to every Firefox process.
        "fonts.conf": b'<?xml version="1.0"?>\n'
                      b'<fontconfig>\n'
                      b'  <dir>/disk/firefox/fonts</dir>\n'
                      b'  <dir>/disk/fonts</dir>\n'
                      b'  <cachedir>/tmp/fc-cache</cachedir>\n'
                      b'</fontconfig>\n',
    }
    for name, data in etc.items():
        tmp = os.path.join(BUILD, "ff-etc-" + name)
        with open(tmp, "wb") as f:
            f.write(data)
        inject(hostfs, fs, tmp, "/etc/" + name)
        os.unlink(tmp)
    for spec in a.extra:
        host, guest = spec.split(":", 1)
        inject(hostfs, fs, host, guest)
        print(f"make_image: extra {host} -> {guest}")
    print("make_image: injected /etc seed files")

    args = [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", os.path.join(BUILD, "stage1.bin"),
            "--stage2", os.path.join(BUILD, "stage2.bin"),
            "--kernel", os.path.join(BUILD, "kernel.bin"),
            "--fs", fs, "--out", a.out, "--size-mb", str(a.disk_mb)]
    esp = os.path.join(BUILD, "efi-fat.img")
    if not a.no_esp and os.path.exists(esp):
        args += ["--efi", esp]
    subprocess.run(args, check=True)
    relocate_kernel(a.out, os.path.join(BUILD, "kernel.bin"))
    if not a.keep_fs:
        os.unlink(fs)
    print(f"make_image: wrote {a.out} ({os.path.getsize(a.out) // 1048576} MiB, "
          f"{os.stat(a.out).st_blocks * 512 // 1048576} MiB allocated)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
