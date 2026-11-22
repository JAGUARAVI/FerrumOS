#!/usr/bin/env python3
"""FerrumOS browser PNG image test (BIOS, screenshots + serial checks).

Boots a copy of the BIOS image under QEMU/TCG with the i440fx machine so the
ATA/FerrumFS partition is mounted, injects the file:// fixtures into a copy of
FerrumFS, and serves the HTTP fixtures from tests/browser/site.

Checks:
  * PNG decoding: RGB quadrants + magenta centre, palette, greyscale, RGBA
    alpha (colour types 0/2/3/6 and filters used by Pillow)
  * width/height attributes, intrinsic size, and aspect preservation when only
    width is given; inline-block and block images both paint pixels
  * cache hits for a repeated URL and no refetch on PageDown
  * file:// relative image resolution and painting
  * malformed/oversized/16-bit/missing images keep the placeholder + alt text
  * Ctrl+Q exits 0 (no panic)

Usage:
    tests/browser/img_test.py
    tests/browser/img_test.py --image build/ferrum-bios.img --keep
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import browser_test as bt  # noqa: E402

ROOT = bt.ROOT
BUILD = bt.BUILD
SITE = bt.SITE
FS_TYPE = 0x99


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    if not os.path.exists(exe):
        raise bt.Fail("hostfs build did not produce hostfs/target/release/hostfs")
    return exe


def find_fs_partition(disk: bytes):
    if len(disk) < 512 or disk[510:512] != b"\x55\xaa":
        raise bt.Fail("not an MBR disk image")
    for i in range(4):
        off = 446 + 16 * i
        if disk[off + 4] == FS_TYPE:
            lba, sectors = struct.unpack_from("<II", disk, off + 8)
            if lba and sectors:
                return lba, sectors
    raise bt.Fail("no FerrumFS (type 0x99) partition in the BIOS image")


def inject_files(base_image: str, files, work: str) -> str:
    fs_base = os.path.join(BUILD, "ferrumfs.img")
    if not os.path.exists(fs_base):
        raise bt.Fail(f"missing {fs_base}; run make")
    hostfs = build_hostfs()
    fs = os.path.join(work, "ferrumfs-img.img")
    shutil.copyfile(fs_base, fs)
    for host, guest in files:
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)
    disk = bytearray(open(base_image, "rb").read())
    lba, sectors = find_fs_partition(disk)
    payload = open(fs, "rb").read()
    if len(payload) > sectors * 512:
        raise bt.Fail(f"FerrumFS payload {len(payload)} > partition {sectors * 512}")
    off = lba * 512
    disk[off:off + len(payload)] = payload
    out = os.path.join(work, "disk.img")
    with open(out, "wb") as f:
        f.write(disk)
    return out


IMG_LINE = re.compile(
    rb"\[browserimg\] idx=(\d+) x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+) "
    rb"iw=(\d+) ih=(\d+) img=(\d+) inline=(\d+) src=([^\r\n]*)")
LOAD_LINE = re.compile(
    rb"\[browserimg\] load idx=(\d+) status=(\S+)(?: source=(\S+))? url=([^\r\n]*)")
ERR_LINE = re.compile(
    rb"\[browserimg\] error idx=(\d+) err=(\S+)(?: url=([^\r\n]*))?")
SUM_LINE = re.compile(
    rb"\[browserimg\] summary images=(\d+) loaded=(\d+) cache_bytes=(\d+)")


def parse_images(text: bytes):
    imgs = []
    for m in IMG_LINE.finditer(text):
        imgs.append({
            "idx": int(m.group(1)),
            "x": int(m.group(2)), "y": int(m.group(3)),
            "w": int(m.group(4)), "h": int(m.group(5)),
            "iw": int(m.group(6)), "ih": int(m.group(7)),
            "img": int(m.group(8)), "inline": int(m.group(9)),
            "src": m.group(10).decode("latin-1", "replace"),
        })
    loads = [{
        "idx": int(m.group(1)),
        "status": m.group(2).decode("latin-1", "replace"),
        "source": (m.group(3) or b"").decode("latin-1", "replace"),
        "url": m.group(4).decode("latin-1", "replace"),
    } for m in LOAD_LINE.finditer(text)]
    errs = [{
        "idx": int(m.group(1)),
        "err": m.group(2).decode("latin-1", "replace"),
        "url": (m.group(3) or b"").decode("latin-1", "replace"),
    } for m in ERR_LINE.finditer(text)]
    summ = SUM_LINE.search(text)
    summary = None
    if summ:
        summary = {
            "images": int(summ.group(1)),
            "loaded": int(summ.group(2)),
            "cache_bytes": int(summ.group(3)),
        }
    return imgs, loads, errs, summary


def near(px, w, x, y, rgb, tol=12):
    r, g, b = bt.pixel(px, w, x, y)
    return (abs(r - rgb[0]) <= tol and abs(g - rgb[1]) <= tol
            and abs(b - rgb[2]) <= tol)


def region_count_near(px, w, h, rect, rgb, tol=12):
    x0, y0, x1, y1 = rect
    n = 0
    for y in range(max(0, y0), min(h, y1)):
        for x in range(max(0, x0), min(w, x1)):
            if near(px, w, x, y, rgb, tol):
                n += 1
    return n


def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    log = []
    shots = []
    failures = []
    server = None

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    def check_color(px, w, name, x, y, rgb, tol=12):
        r, g, b = bt.pixel(px, w, x, y)
        ok = near(px, w, x, y, rgb, tol)
        check(ok, f"{name}: pixel ({x},{y}) = ({r},{g},{b}) expected ~{rgb}")
        if not ok:
            note(f"         actual ({r},{g},{b})")

    if args.net:
        ports = list(range(8000, 8020))
        if args.http_port:
            ports = [args.http_port] + [p for p in ports if p != args.http_port]
        for port in ports:
            try:
                server = bt.start_http_server(port)
                args.http_port = port
                break
            except OSError:
                continue
        if server is None:
            note("img-test: no free HTTP port on 127.0.0.2:8000..8019")
            return 1

    sess = bt.Session(args, machine="pc")
    work = None
    try:
        if not os.path.exists(args.image):
            raise bt.Fail(f"missing image: {args.image}; run make")
        work = tempfile.mkdtemp(prefix="ferrum-img-fs-")
        disk = inject_files(os.path.abspath(args.image), [
            (os.path.join(SITE, "img-file.html"), "/img-file.html"),
            (os.path.join(SITE, "img-bad.html"), "/img-bad.html"),
            (os.path.join(SITE, "quad.png"), "/quad.png"),
            (os.path.join(SITE, "pal.png"), "/pal.png"),
            (os.path.join(SITE, "filters.png"), "/filters.png"),
            (os.path.join(SITE, "stored.png"), "/stored.png"),
            (os.path.join(SITE, "fixed.png"), "/fixed.png"),
            (os.path.join(SITE, "grayalpha.png"), "/grayalpha.png"),
            (os.path.join(SITE, "bad.png"), "/bad.png"),
            (os.path.join(SITE, "notpng.txt"), "/notpng.txt"),
            (os.path.join(SITE, "huge.png"), "/huge.png"),
            (os.path.join(SITE, "sixteen.png"), "/sixteen.png"),
        ], work)
        sess.disk = disk
        note(f"booting injected BIOS image ({args.image}) with i440fx + FerrumFS")
        sess.start()
        if sess.tablet_index is not None:
            note(f"  pointer: virtio-tablet abs (mouse #{sess.tablet_index})")
        boot = sess.serial.read_until(b"ferrum:/#", timeout=args.timeout)
        if b"KERNEL PANIC" in boot:
            raise bt.Fail("kernel panic during boot")
        note("boot prompt seen")

        base_url = f"http://10.0.2.2:{args.http_port}"
        mark = len(sess.serial.transcript)
        sess.serial.type_text(f"run /bin/browser {base_url}/img.html\n".encode(), delay=0.012)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=200" in load, "img.html served over HTTP 200")
        check(b"title=IMG-HTTP-OK" in load, "img.html title parsed")
        geom = sess.read_line_after(b"[browsergeom] ", timeout=30)
        m = re.search(rb"\[browsergeom\] (\d+)x(\d+) viewport@(\d+),(\d+),(\d+),(\d+)", geom)
        if not m:
            raise bt.Fail(f"browser geometry missing: {geom!r}")
        fw, fh, vx, vy, vw, vh = (int(v) for v in m.groups())
        note(f"framebuffer {fw}x{fh}, viewport {vw}x{vh} at {vx},{vy}")

        text = bytes(sess.serial.transcript[mark:])
        imgs, loads, errs, summary = parse_images(text)
        note(f"  image commands={len(imgs)} loads={len(loads)} errors={len(errs)} summary={summary}")
        check(len(imgs) == 6, "img.html produced 6 image commands")
        check(len(errs) == 0, "no image load errors on the valid HTTP page")
        check(summary is not None and summary["loaded"] == 6,
              "all 6 HTTP images decoded into the cache")
        cached = [l for l in loads if l["source"] == "cache"]
        note(f"  cache hits={len(cached)} fetches={len(loads) - len(cached)}")
        check(len(cached) >= 2, "repeated quad.png/pal.png URLs hit the decoded cache")
        if len(imgs) != 6:
            raise bt.Fail("unexpected image command count; cannot sample")

        quad, pal, half, inline, gray, alpha = imgs
        check(quad["w"] == 128 and quad["h"] == 128,
              "width/height attributes set the 128x128 quadrant box")
        check(pal["w"] == 32 and pal["h"] == 32,
              "palette image uses its 32x32 intrinsic size")
        check(half["w"] == 64 and half["h"] == 64,
              "width-only image preserves the 64x64 aspect ratio")
        check(inline["w"] == 32 and inline["h"] == 32 and inline["inline"] == 1,
              "inline-block image is laid out by the inline path")
        check(inline["x"] > 100,
              "inline image follows preceding text on the same line (x > 100)")
        check(gray["w"] == 16 and gray["h"] == 16, "greyscale intrinsic size honoured")
        check(alpha["w"] == 16 and alpha["h"] == 16, "RGBA intrinsic size honoured")
        check(all(i["img"] != 0 and i["iw"] > 0 for i in imgs),
              "every valid image has decoded dimensions")

        # Park the pointer over plain page background, away from the images.
        sess.aim_abs(fw // 2, fh - 40, fw, fh)
        time.sleep(0.4)
        png, w, h, px = sess.screenshot("browser-img-http", settle=1.5)
        shots.append(png)
        st = bt.stats(px, w, h)
        note(f"  screenshot {png} {w}x{h} colors={st['colors']} bright={st['bright']} dark={st['dark']}")
        check((w, h) == (fw, fh), "screenshot matches framebuffer size")
        check(st["colors"] > 20, "HTTP image page is coloured")

        def sy(img):
            return vy + img["y"]

        check_color(px, w, "quadrant red (top-left)",
                    quad["x"] + 32, sy(quad) + 32, (255, 0, 0))
        check_color(px, w, "quadrant green (top-right)",
                    quad["x"] + 96, sy(quad) + 32, (0, 255, 0))
        check_color(px, w, "quadrant blue (bottom-left)",
                    quad["x"] + 32, sy(quad) + 96, (0, 0, 255))
        check_color(px, w, "quadrant yellow (bottom-right)",
                    quad["x"] + 96, sy(quad) + 96, (255, 255, 0))
        check_color(px, w, "quadrant magenta centre",
                    quad["x"] + 64, sy(quad) + 64, (255, 0, 255))
        check_color(px, w, "palette cyan half", pal["x"] + 8, sy(pal) + 8, (0, 200, 255))
        check_color(px, w, "palette orange half", pal["x"] + 24, sy(pal) + 8, (255, 120, 0))
        check_color(px, w, "palette magenta centre", pal["x"] + 16, sy(pal) + 16, (255, 0, 255))
        check_color(px, w, "scaled quad red", half["x"] + 16, sy(half) + 16, (255, 0, 0))
        check_color(px, w, "scaled quad blue", half["x"] + 16, sy(half) + 48, (0, 0, 255))
        check_color(px, w, "scaled quad yellow", half["x"] + 48, sy(half) + 48, (255, 255, 0))
        check_color(px, w, "inline palette cyan", inline["x"] + 8, sy(inline) + 8, (0, 200, 255))
        check_color(px, w, "inline palette orange", inline["x"] + 24, sy(inline) + 8, (255, 120, 0))
        check_color(px, w, "greyscale pixel", gray["x"] + 8, sy(gray) + 8, (160, 160, 160))
        check_color(px, w, "RGBA alpha over black", alpha["x"] + 8, sy(alpha) + 8, (128, 0, 0), tol=3)

        # --- scroll still repaints from the cache ---------------------------
        before = px
        scroll_mark = len(sess.serial.transcript)
        sess.monitor.key("pgdn")
        time.sleep(1.8)
        png, w, h, scrolled = sess.screenshot("browser-img-scroll", settle=1.0)
        shots.append(png)
        diff = bt.region_diff(before, scrolled, w, h, (vx, vy, vx + vw, vy + vh))
        note(f"  scroll changed pixels={diff}")
        check(diff > 800, "PageDown scrolls the PNG page")
        sess.serial.drain(0.4)
        tail = bytes(sess.serial.transcript[scroll_mark:])
        check(b"[browserimg] load" not in tail,
              "scrolling repaints from the cache without refetching images")
        sess.monitor.key("home")
        time.sleep(0.8)

        # --- file:// relative image resolution ------------------------------
        mark = len(sess.serial.transcript)
        sess.serial.type_text(b"\x0c", delay=0.15)
        time.sleep(0.2)
        sess.serial.type_text(b"file:///disk/img-file.html\n", delay=0.03)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=file" in load, "img-file.html loaded from FerrumFS")
        check(b"title=IMG-FILE-OK" in load, "file page title parsed")
        text = bytes(sess.serial.transcript[mark:])
        imgs, loads, errs, summary = parse_images(text)
        note(f"  file image commands={len(imgs)} loads={len(loads)} errors={len(errs)}")
        check(len(imgs) == 6 and summary is not None and summary["loaded"] == 6,
              "all six file:// images decoded")
        check(not errs, "no file:// image errors")
        check(any("file:///disk/quad.png" in l["url"] for l in loads),
              "relative src=quad.png resolved to file:///disk/quad.png")
        check(any(l["url"] == "file:///disk/pal.png" for l in loads),
              "absolute file:///disk/pal.png src used verbatim")
        if len(imgs) != 6:
            raise bt.Fail("file image command count mismatch")
        fq, fp, filt, stored, fixed, ga = imgs
        check(fq["w"] == 96 and fq["h"] == 96, "file image width/height attributes honoured")
        check(fp["w"] == 48 and fp["h"] == 48, "file palette width-only aspect honoured")
        check(filt["w"] == 160 and filt["h"] == 40,
              "filter-matrix image width/height attributes honoured")
        check(stored["w"] == 32 and fixed["w"] == 32 and ga["w"] == 32,
              "stored/fixed/grey-alpha boxes are 32x32")
        sess.aim_abs(fw // 2, fh - 40, fw, fh)
        time.sleep(0.4)
        png, w, h, px = sess.screenshot("browser-img-file", settle=1.2)
        shots.append(png)
        check_color(px, w, "file quad red", fq["x"] + 24, vy + fq["y"] + 24, (255, 0, 0))
        check_color(px, w, "file quad green", fq["x"] + 72, vy + fq["y"] + 24, (0, 255, 0))
        check_color(px, w, "file quad blue", fq["x"] + 24, vy + fq["y"] + 72, (0, 0, 255))
        check_color(px, w, "file palette cyan", fp["x"] + 12, vy + fp["y"] + 12, (0, 200, 255))
        fy = vy + filt["y"]
        for band, rgb, name in [
            (2, (255, 0, 0), "filter 0"),
            (6, (0, 255, 0), "filter 1"),
            (10, (0, 0, 255), "filter 2"),
            (14, (255, 255, 0), "filter 3"),
            (18, (255, 0, 255), "filter 4"),
        ]:
            check_color(px, w, f"PNG {name} row", filt["x"] + 20, fy + band, rgb)
        sy0 = vy + stored["y"]
        check_color(px, w, "stored-deflate red row", stored["x"] + 8, sy0 + 1, (255, 0, 0))
        check_color(px, w, "stored-deflate blue row", stored["x"] + 8, sy0 + 5, (0, 0, 255))
        fx0 = vy + fixed["y"]
        check_color(px, w, "fixed-Huffman green row", fixed["x"] + 8, fx0 + 3, (0, 255, 0))
        check_color(px, w, "fixed-Huffman yellow row", fixed["x"] + 8, fx0 + 7, (255, 255, 0))
        check_color(px, w, "grey+alpha blend over #080808",
                    ga["x"] + 16, vy + ga["y"] + 16, (68, 68, 68), tol=2)

        # --- malformed / unsupported images fall back cleanly --------------
        mark = len(sess.serial.transcript)
        sess.serial.type_text(b"\x0c", delay=0.15)
        time.sleep(0.2)
        sess.serial.type_text(b"file:///disk/img-bad.html\n", delay=0.03)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=file" in load, "img-bad.html loaded from FerrumFS")
        check(b"title=IMG-BAD-OK" in load, "bad-image page title parsed")
        text = bytes(sess.serial.transcript[mark:])
        imgs, loads, errs, summary = parse_images(text)
        note(f"  bad image commands={len(imgs)} errors={len(errs)} summary={summary}")
        codes = {e["err"] for e in errs}
        note(f"  malformed error codes={sorted(codes)}")
        check(len(imgs) == 5, "bad page laid out five image placeholders")
        if len(imgs) != 5:
            raise bt.Fail("bad-image command count mismatch")
        check("truncated" in codes, "truncated PNG rejected as truncated")
        check("signature" in codes, "non-PNG payload rejected by signature")
        check("file" in codes, "missing image reported as a file error")
        check("dimensions" in codes, "4097px image rejected by the dimension cap")
        check("bit-depth" in codes, "16-bit PNG rejected by the bit-depth check")
        check(summary is not None and summary["loaded"] == 0,
              "no malformed image entered the decoded cache")
        sess.aim_abs(fw // 2, fh - 40, fw, fh)
        time.sleep(0.4)
        png, w, h, px = sess.screenshot("browser-img-bad", settle=1.2)
        shots.append(png)
        for i, img in enumerate(imgs):
            rect = (img["x"], vy + img["y"], img["x"] + img["w"], vy + img["y"] + img["h"])
            bg = region_count_near(px, w, h, rect, (0x0B, 0x11, 0x19), tol=6)
            check(bg > 100, f"placeholder {i} has the dark IMG panel background ({bg} px)")
            magenta = region_count_near(px, w, h, rect, (255, 0, 255), tol=6)
            check(magenta == 0, f"placeholder {i} does not paint decoded pixels")
        alt_pixels = region_count_near(px, w, h,
                                       (imgs[0]["x"], vy + imgs[0]["y"],
                                        imgs[0]["x"] + imgs[0]["w"],
                                        vy + imgs[0]["y"] + imgs[0]["h"]),
                                       (0xE8, 0xA3, 0x3D), tol=20)
        text_pixels = region_count_near(px, w, h,
                                        (imgs[0]["x"], vy + imgs[0]["y"],
                                         imgs[0]["x"] + imgs[0]["w"],
                                         vy + imgs[0]["y"] + imgs[0]["h"]),
                                        (0x8B, 0x98, 0xAD), tol=25)
        check(alt_pixels > 5, "placeholder IMG label drawn")
        check(text_pixels > 10, "alt text drawn in the placeholder")

        # --- no crash -------------------------------------------------------
        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=30)
        last = tail.decode("latin-1", "replace").strip().splitlines()[-1]
        note("serial after Ctrl+Q: " + last)
        check(b"run: pid" in tail and b"exited (0)" in tail,
              "Ctrl+Q exited the browser with status 0")
        png, w, h, px = sess.screenshot("browser-img-shell", settle=0.8)
        shots.append(png)

    except bt.Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        if server:
            server.shutdown()
            server.server_close()
        try:
            if sess.serial:
                sess.serial.drain(0.3)
        except Exception:
            pass
        sess.stop()
        try:
            text = "\n".join(log) + "\n"
            if sess.serial:
                text += "\n--- serial transcript ---\n"
                text += bytes(sess.serial.transcript).decode("latin-1", "replace")
            path = os.path.join(BUILD, "browser-img-test.log")
            with open(path, "w") as f:
                f.write(text)
            note(f"log: {path}")
        except Exception:
            pass
        if not args.keep:
            shutil.rmtree(sess.dir, ignore_errors=True)
        else:
            note(f"kept temp dir: {sess.dir}")
        if work and not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    note("")
    note("screenshots:")
    for s in shots:
        note(f"  {s}")
    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        return 1
    note("RESULT: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=180.0)
    ap.add_argument("--http-port", type=int, default=0,
                    help="host fixture port (0 = auto-select from 8000..8019)")
    ap.add_argument("--no-net", action="store_true", help="offline mode is not supported by this test")
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep the temp dir")
    args = ap.parse_args()
    args.net = True
    if args.no_net:
        print("img_test.py needs the HTTP fixture; --no-net is unsupported", file=sys.stderr)
        return 2
    if args.no_kvm:
        args.kvm = False
    else:
        args.kvm = os.path.exists("/dev/kvm")
    return run(args)


if __name__ == "__main__":
    sys.exit(main())
