#!/usr/bin/env python3
"""Build the 2 GiB FerrumOS image with the Firefox bundle.

Layout (2 GiB sparse hybrid image):
    LBA 0        MBR + stage1
    LBA 1..64    stage2
    LBA 128      kernel flat binary
    LBA 2048     64 MiB FAT32 ESP (UEFI, optional)
    LBA 135168   1.5 GiB FerrumFS2 partition (type 0x99)

The FerrumFS2 partition holds:
    /firefox/**   the real Mozilla Firefox Linux x86_64 bundle
    /lib/**       the host shared-library closure of libxul.so, flat
    /lib64/ld-linux-x86-64.so.2
    /etc/fonts/** minimal fontconfig (optional)
    /etc/passwd, /etc/group

`hostfs --put-list` injects the whole bundle in one FFS2 transaction.  The
disk image is built by tools/mkdisk.py; fix_layout.py is not run for the
Firefox image because the ESP is optional and the FFS2 partition is far past
any kernel growth.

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
SYSTEM_FONTS = os.path.join(ROOT, "system", "fonts")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
FFS2_MKFS = os.path.join(ROOT, "ffs2", "target", "release", "ffs2-mkfs")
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


# Firefox update-staging and runtime state.  A *live* Firefox run in the shared
# bundle (the release gate, a manual `run /disk/firefox/firefox-bin`, a parallel
# test) creates `updated/` as a full second copy of the bundle, plus `updates/`,
# `.parentlock`, `active-update.xml` and `updates.xml`.  None of them are in the
# pinned tarball (checked byte-for-byte: the tarball has 51 files; these five
# are extra), none of them belong in the image, and walking `updated/` while the
# run is still writing duplicated ~278 MiB into `/firefox` and aborted the build
# with a racing `FileNotFoundError` on a file that vanished mid-walk.
# `update-settings.ini` is *shipped* and must stay.
#
# The same applies to the caches the browser fills in its own directory.  The
# shared cache here once grew a 519 MiB `updated/` staging tree, which
# `walk_files` injected verbatim, filled the 1.5 GiB FFS2 partition and made
# Firefox die at startup with ENOSPC (580 MiB free instead of 1124 MiB).  Ship
# the pinned program, not a previous run's state.
BUNDLE_SKIP_DIRS = {
    "updated",          # application-update staging (full second copy)
    "updates",          # staged update archives
    "Crash Reports",
    "minidumps",
    "crashes",
    "cache2",
    "startupCache",
    "__pycache__",
}
BUNDLE_SKIP_FILES = {".parentlock", "active-update.xml", "updates.xml"}


def walk_files(root: str):
    for dirpath, dirnames, filenames in os.walk(root):
        # Prune runtime state so a used/auto-updated cache cannot silently
        # change what the image contains.
        dirnames[:] = sorted(d for d in dirnames if d not in BUNDLE_SKIP_DIRS)
        for name in sorted(filenames):
            if name in BUNDLE_SKIP_FILES:
                continue
            host = os.path.join(dirpath, name)
            link = os.path.join(dirpath, name)
            if os.path.islink(link):
                # Resolve symlinks (Firefox bundle has none today; libs may).
                host = os.path.realpath(link)
                rel = os.path.relpath(link, root)
            else:
                rel = os.path.relpath(host, root)
            # A concurrent Firefox run can delete or create a file between the
            # directory read and the stat.  Skipping a vanished entry keeps the
            # image build deterministic instead of aborting on a transient.
            if not os.path.isfile(host):
                continue
            yield host, rel


def inject(hostfs: str, image: str, puts: list[tuple[str, str]],
           src: str, guest: str) -> None:
    puts.append((src, guest))


def relocate_kernel(image: str, kernel_path: str) -> None:
    """Move the flat kernel after the FFS2 partition and fix the header.

    The 16 MiB kernel link address means the header's load field must stay
    `0x01000000`.  `tools/mkdisk.py` writes the ESP at LBA 2048, which a
    2 MiB kernel overruns, so the kernel lives after the last partition and
    the stage2 header points there.  The FFS2/ESP partition entries are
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
                    help="optional additional font injected under /disk/fonts")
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
    fs = os.path.join(BUILD, "firefox-ffs2.img")
    print(f"make_image: formatting {a.fs_mb} MiB FerrumFS2 at {fs}")
    subprocess.run([FFS2_MKFS, "--size-mb", str(a.fs_mb), "--label", "FERRUM",
                    "--out", fs], check=True)
    puts: list[tuple[str, str]] = []

    n = 0
    total = 0
    for host, rel in walk_files(a.bundle):
        guest = "/firefox/" + rel.replace(os.sep, "/")
        inject(hostfs, fs, puts, host, guest)
        try:
            total += os.path.getsize(host)
        except OSError:
            # Vanished between walk_files() and here (a concurrent live Firefox
            # run mutated the shared bundle).  The entry was already skipped by
            # walk_files if it was missing at yield time; this only guards the
            # narrow window after it, and must not abort the image build.
            pass
        n += 1
    print(f"make_image: injected Firefox bundle ({n} files, {total / 1048576:.1f} MiB)")

    nlib = 0
    for name in sorted(os.listdir(a.libdir)):
        path = os.path.join(a.libdir, name)
        if not os.path.isfile(path):
            continue
        inject(hostfs, fs, puts, path, "/lib/" + name)
        nlib += 1
    inject(hostfs, fs, puts, a.ld, "/lib64/ld-linux-x86-64.so.2")
    print(f"make_image: injected {nlib} system libraries + ld-linux")

    # Writable M1 profile: text prefs plus the real NSS SQL store generated by
    # stage-profile.py (empty-password cert9.db/key4.db/pkcs11.txt, host CA
    # bundle and explicit C,, trust policy).  The DB is not synthesized here;
    # its SHA-256 and root count are in default/nss-policy.json.
    np = 0
    for host, rel in walk_files(a.profile):
        inject(hostfs, fs, puts, host, "/firefox-profile/" + rel.replace(os.sep, "/"))
        np += 1
    print(f"make_image: injected profile ({np} files, "
          f"{'NSS store' if all(have_nss) else 'text-only'}) at /firefox-profile")

    inject(hostfs, fs, puts, a.page, "/firefox-test.html")
    print("make_image: injected local test page /firefox-test.html")

    fonts = []
    if os.path.isdir(SYSTEM_FONTS):
        for name in sorted(os.listdir(SYSTEM_FONTS)):
            path = os.path.join(SYSTEM_FONTS, name)
            if os.path.isfile(path) and name.lower().endswith((".ttf", ".otf")):
                fonts.append(path)
    if a.font and os.path.isfile(a.font):
        fonts.append(a.font)
    seen = set()
    for font in fonts:
        base = os.path.basename(font)
        if base in seen:
            continue
        seen.add(base)
        inject(hostfs, fs, puts, font, "/fonts/" + base)
    licdir = os.path.join(SYSTEM_FONTS, "licenses")
    nlic = 0
    if os.path.isdir(licdir):
        for name in sorted(os.listdir(licdir)):
            path = os.path.join(licdir, name)
            if os.path.isfile(path):
                inject(hostfs, fs, puts, path, "/fonts/licenses/" + name)
                nlic += 1
    if fonts:
        print(f"make_image: injected {len(seen)} font faces and {nlic} licenses "
              f"-> /disk/fonts")
    else:
        print("make_image: no system fonts found; page text may not render",
              file=sys.stderr)
    fonts_conf = os.path.join(SYSTEM_FONTS, "fonts.conf")
    if os.path.isfile(fonts_conf):
        fonts_conf_data = open(fonts_conf, "rb").read()
    else:
        fonts_conf_data = (b'<?xml version="1.0"?>\n<fontconfig>\n'
                           b'  <dir>/disk/fonts</dir>\n'
                           b'  <cachedir>/tmp/fc-cache</cachedir>\n'
                           b'</fontconfig>\n')

    # A tiny /etc on the FFS2 partition.  The Linux ABI maps /etc to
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
        "fonts.conf": fonts_conf_data,
    }
    etc_tmp: list[str] = []
    for name, data in etc.items():
        tmp = os.path.join(BUILD, "ff-etc-" + name)
        with open(tmp, "wb") as f:
            f.write(data)
        etc_tmp.append(tmp)
        inject(hostfs, fs, puts, tmp, "/etc/" + name)
    for spec in a.extra:
        host, guest = spec.split(":", 1)
        inject(hostfs, fs, puts, host, guest)
        print(f"make_image: extra {host} -> {guest}")
    print("make_image: injected /etc seed files")

    put_list = os.path.join(BUILD, "firefox-puts.txt")
    with open(put_list, "w") as f:
        for host, guest in puts:
            f.write(f"{host}\t{guest}\n")
    print(f"make_image: injecting {len(puts)} files in one FFS2 transaction")
    r = subprocess.run([hostfs, "--image", fs, "--put-list", put_list],
                       capture_output=True, text=True)
    os.unlink(put_list)
    for tmp in etc_tmp:
        os.unlink(tmp)
    if r.returncode != 0:
        raise SystemExit(f"hostfs --put-list failed:\n{r.stdout}\n{r.stderr}")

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
