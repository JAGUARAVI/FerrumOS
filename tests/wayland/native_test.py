#!/usr/bin/env python3
"""Native-ABI Wayland compositor gate (BIOS, q35, virtio-gpu, QMP).

Boots a disposable FFS2 image with two freestanding native ELFs:

  * `/bin/wayland-native`  -- the `user/wayland/` G6 core built with
    `#![no_std]` + `alloc`, using only `int 0x80`/native syscall:
    AF_UNIX (33/69/70/71), sendmsg/recvmsg + SCM_RIGHTS (72/73), memfd (74),
    mmap_fd MAP_SHARED (75), poll (76), open (8), ioctl (58), read (2);
  * `/bin/wlclient-native` -- a hand-written native Rust wire client.

It proves registry/bind/sync, xdg configure/ack, memfd shm pool + SCM_RIGHTS,
ARGB8888 composite to the virtio-gpu dumb buffer, buffer release/frame, native
evdev pointer/keyboard and ESC -> xdg_toplevel.close, then serves the existing
real `libwayland-client` Linux-ABI client against the same native compositor
(AF_UNIX and SCM_RIGHTS are kernel-level, so the ABI boundary is real).  It
then runs the two-connection Linux-ABI data-device client: selection and
QMP-driven DnD payloads are forwarded by the native compositor.  It also runs
the Linux-ABI wl_subcompositor/wl_subsurface stage test, the xdg_popup/
xdg_positioner grab/dismiss stages, subsurface input-region inheritance,
wp_viewporter/fractional-scale pixels and the wl_touch no-device honesty
probe through the same native core.

A second boot with `-vga std` and no virtio-gpu proves the native binary
presents through the firmware framebuffer instead of going headless.

This is still a minimal wl_shm/xdg-shell core, not Weston/Sway/Hyprland/GTK.

Usage: tests/wayland/native_test.py [--keep]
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
import wayland_test as w  # noqa: E402
import libwayland_test as lw  # noqa: E402

BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
CLIENT = os.path.join(BUILD, "diskbin", "wlclient-native")
LIB_CLIENT = os.path.join(BUILD, "diskbin", "wlclient-libwayland")
DATA_CLIENT = os.path.join(BUILD, "diskbin", "wl_shm_client")
LOG = os.path.join(BUILD, "wayland-native-test.log")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def make_disk(work: str) -> str:
    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, COMPOSITOR, CLIENT,
                 LIB_CLIENT, DATA_CLIENT):
        if not os.path.exists(path):
            fail(f"missing build artifact {path}; run make test-wayland-native after make")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = w.build_hostfs()

    def put(src: str, dst: str) -> None:
        r = subprocess.run([hostfs, "--image", fs, "--put", src, dst],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail(f"hostfs put {src} {dst}: {r.stdout}{r.stderr}")

    put(COMPOSITOR, "/bin/wayland-native")
    put(CLIENT, "/bin/wlclient-native")
    put(LIB_CLIENT, "/bin/wlclient-libwayland")
    put(DATA_CLIENT, "/bin/wl_shm_client")
    for src, guest in lw.runtime_deps(LIB_CLIENT):
        put(src, guest)
    disk = os.path.join(work, "disk.img")
    r = subprocess.run(
        [sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2,
         "--kernel", KERNEL, "--fs", fs, "--out", disk],
        capture_output=True, text=True,
    )
    if r.returncode != 0:
        fail("mkdisk failed:\n" + r.stdout + r.stderr)
    return disk


def read_line(s, marker: bytes, timeout: float = 10) -> bytes:
    out = s.serial.read_until(marker, timeout)
    if marker in out:
        out += s.serial.read_until(b"\n", 2)
    return out


def read_map(text: bytes):
    m = re.search(
        rb"WAYLAND-MAP client=(\d+) surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
        text)
    if not m:
        fail(f"no complete WAYLAND-MAP line: {text[-2500:]!r}")
    x, y, cw, ch = (int(v) for v in m.groups()[1:])
    return x, y, cw, ch


def run_virtio(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    s = w.Session(disk, virtio=True, keep=keep)
    shot_native = os.path.join(BUILD, "wayland-native-client.ppm")
    shot_lib = os.path.join(BUILD, "wayland-native-libwayland.ppm")
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 150)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("virtio: kernel did not boot")

        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 180)
        transcript.append(ready)
        tail = s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(tail)
        allready = ready + tail
        if b"WAYLAND-DRM card0" not in allready:
            fail("virtio: native compositor did not initialise DRM: "
                 + repr(allready[-1500:]))
        if b"abi=native" not in allready:
            fail("virtio: WAYLAND-READY did not report abi=native")
        if b"WAYLAND-NODRM" in allready:
            fail("virtio: native compositor reported no DRM")
        m = re.search(rb"mode=(\d+)x(\d+)", allready)
        if not m:
            fail("virtio: no output mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        print(f"  native compositor ready: {out_w}x{out_h}, DRM card0")

        # --- native wire client ----------------------------------------
        s.serial.send("run /disk/bin/wlclient-native --socket /run/wayland-0")
        out = s.serial.read_until(b"WL-NATIVE-READY", 120)
        transcript.append(out)
        if b"WL-NATIVE-READY" not in out:
            more = s.serial.read_until(b"WL-NATIVE-FAIL", 10)
            transcript.append(more)
            fail("native client did not become ready: " + repr((out + more)[-2500:]))
        if b"WL-NATIVE-FAIL" in out:
            fail("native client reported failure: " + repr(out[-2000:]))
        mp = out
        if b"WAYLAND-MAP" not in mp:
            mp += s.serial.read_until(b"WAYLAND-MAP", 20)
        mp += s.serial.read_until(b"\n", 5)
        transcript.append(mp)
        x, y, cw, ch = read_map(mp)
        if (cw, ch) != (640, 480):
            fail(f"native surface is {cw}x{ch}, want 640x480")
        print(f"  native client surface: {x},{y} {cw}x{ch}")

        time.sleep(0.5)
        s.qmp.screendump(shot_native)
        sw, sh, px = w.read_ppm(shot_native)
        if (sw, sh) != (out_w, out_h):
            fail(f"native screendump {sw}x{sh} != compositor mode {out_w}x{out_h}")
        w.check_rgb(px, sw, sh, x + 20, y + 20, (255, 0, 0), "native TL")
        w.check_rgb(px, sw, sh, x + cw - 20, y + 20, (0, 255, 0), "native TR")
        w.check_rgb(px, sw, sh, x + 20, y + ch - 20, (0, 0, 255), "native BL")
        w.check_rgb(px, sw, sh, x + cw - 20, y + ch - 20, (255, 255, 255), "native BR")
        w.check_rgb(px, sw, sh, x + cw // 2, y + ch // 2, (255, 0, 255), "native centre")
        print("  PASS native client QMP pixels: quadrants + magenta centre")
        if w.save_png(shot_native, shot_native[:-4] + ".png"):
            print(f"  wrote {shot_native[:-4]}.png")

        if b"WL-KEYMAP" not in out:
            out += s.serial.read_until(b"WL-KEYMAP", 5)
            transcript.append(out)
        if b"WL-BUFFER-RELEASE" not in out:
            fail("native client did not receive wl_buffer.release")
        if b"WL-CALLBACK" not in out:
            fail("native client did not receive a frame callback")
        print("  PASS native memfd/SCM_RIGHTS shm pool, release and frame callback")

        # --- native evdev input ---------------------------------------
        wait = s.serial.read_until(b"WL-NATIVE-WAIT-INPUT", 20)
        transcript.append(wait)
        if b"WL-NATIVE-WAIT-INPUT" not in wait:
            fail("native client did not enter the input wait")
        if s.tablet_index is None:
            fail("no QEMU tablet for native input injection")
        s.activate_tablet()
        s.tablet(x + cw // 2, y + ch // 2, out_w, out_h)
        enter = s.serial.read_until(b"WL-POINTER-ENTER", 15)
        transcript.append(enter)
        if b"WL-POINTER-ENTER" not in enter:
            fail(f"native client did not receive pointer enter: {enter[-1500:]!r}")
        if b"WL-POINTER-MOTION" not in enter:
            enter += s.serial.read_until(b"WL-POINTER-MOTION", 5)
            transcript.append(enter)
        s.qmp.button(True)
        s.qmp.button(False)
        btn = read_line(s, b"WL-POINTER-BUTTON", 10)
        transcript.append(btn)
        if b"WL-POINTER-BUTTON" not in btn or b"state=1" not in btn:
            fail(f"native client did not receive pointer button: {btn[-1200:]!r}")
        s.qmp.key("a")
        key = read_line(s, b"WL-KEY", 10)
        transcript.append(key)
        if b"key=30 state=1" not in key:
            fail(f"native client did not receive evdev KEY_A: {key[-1200:]!r}")
        s.qmp.key("esc")
        close = s.serial.read_until(b"WL-NATIVE-CLOSE", 15)
        transcript.append(close)
        if b"WL-NATIVE-CLOSE" not in close:
            fail(f"native client did not close on ESC: {close[-1500:]!r}")
        rest = s.serial.read_until(b"ferrum:/# ", 20)
        transcript.append(rest)
        if not re.search(rb"run: pid \d+ exited \(0\)", close + rest):
            fail("native client did not exit 0")
        print("  PASS native evdev pointer enter/button + KEY_A + ESC -> xdg close, exit 0")

        # The QMP KEY_A also reaches the kernel console; clear any character
        # left in the shell line buffer before sending the next command.
        s.serial.send("")
        flush = s.serial.read_until(b"ferrum:/# ", 10)
        transcript.append(flush)

        # --- real libwayland-client against the native compositor -----
        s.serial.send("linux-spawn /disk/bin/wlclient-libwayland")
        out = s.serial.read_until(b"LIBWAYLAND-CLIENT-READY", 120)
        transcript.append(out)
        if b"LIBWAYLAND-CLIENT-READY" not in out:
            more = s.serial.read_until(b"LIBWAYLAND-FAIL", 10)
            transcript.append(more)
            fail("libwayland client did not become ready: "
                 + repr((out + more)[-2500:]))
        if b"LIBWAYLAND-FAIL" in out:
            fail("libwayland client reported failure: " + repr(out[-2000:]))
        if b"WAYLAND-MAP" not in out:
            out += s.serial.read_until(b"WAYLAND-MAP", 20)
        out += s.serial.read_until(b"\n", 5)
        transcript.append(out)
        lx, ly, lw_, lh = read_map(out)
        if (lw_, lh) != (640, 480):
            fail(f"libwayland surface is {lw_}x{lh}, want 640x480")
        time.sleep(0.3)
        s.qmp.screendump(shot_lib)
        sw, sh, px = w.read_ppm(shot_lib)
        if (sw, sh) != (out_w, out_h):
            fail(f"libwayland screendump {sw}x{sh} != mode {out_w}x{out_h}")
        w.check_rgb(px, sw, sh, lx + 20, ly + 20, (255, 0, 0), "libwayland TL")
        w.check_rgb(px, sw, sh, lx + lw_ - 20, ly + 20, (0, 255, 0), "libwayland TR")
        w.check_rgb(px, sw, sh, lx + 20, ly + lh - 20, (0, 0, 255), "libwayland BL")
        w.check_rgb(px, sw, sh, lx + lw_ - 20, ly + lh - 20, (255, 255, 255), "libwayland BR")
        w.check_rgb(px, sw, sh, lx + lw_ // 2, ly + lh // 2, (255, 0, 255), "libwayland centre")
        print("  PASS real libwayland-client served by the native compositor; QMP pixels")
        if w.save_png(shot_lib, shot_lib[:-4] + ".png"):
            print(f"  wrote {shot_lib[:-4]}.png")
        done = s.serial.read_until(b"LIBWAYLAND-CLIENT-DONE", 120)
        transcript.append(done)
        if b"LIBWAYLAND-CLIENT-DONE" not in done:
            fail(f"libwayland client did not finish: {done[-1500:]!r}")
        if b"LIBWAYLAND-FAIL" in bytes(s.serial.all):
            fail("libwayland client reported failure")
        print("  PASS libwayland client configure/ack, memfd pool, release/frame")

        # --- shared data-device core served by the native compositor -----
        # The static Linux-ABI wire client opens two connections, performs a
        # selection transfer, then QMP drives a real drag-and-drop payload.
        w.run_data_device(s, out_w, out_h, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor wl_data_device clipboard + DnD payloads")
        w.run_subsurface(s, out_w, out_h, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor wl_subcompositor/wl_subsurface stacks")
        w.run_popup(s, out_w, out_h, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor xdg_popup/xdg_positioner grab/dismiss (QMP)")

        # A popup parent cycle must be a logged protocol error, not a
        # stack-overflow abort: the native core shares dismiss_popup_tree()
        # with the Linux-ABI build.
        out = w.run_probe(s, "popup-cycle", transcript, "/disk/bin/wl_shm_client")
        code = re.search(rb"WL-ERROR-OK mode=popup-cycle object=(\d+) code=(\d+)", out)
        if not code or code.group(2) != b"3":
            fail(f"native compositor popup-cycle error mismatch: {out[-1200:]!r}")
        print("  PASS native compositor rejects a popup parent cycle and survives")
        w.run_region(s, out_w, out_h, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor subsurface input-region inheritance")
        w.run_viewport(s, out_w, out_h, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor wp_viewporter + fractional scale")
        w.run_touch(s, transcript, "/disk/bin/wl_shm_client")
        print("  PASS native compositor wl_touch no-device honesty")

        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("virtio: kernel panic in transcript")
    finally:
        s.stop()


def run_headless(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    """No virtio-gpu: the compositor must use the firmware framebuffer.

    `/dev/dri/card0` is absent, so there is no KMS page-flip path.  The
    compositor's fallback is the boot framebuffer the text console uses, and
    a client's commit must reach it -- the historical `WAYLAND-HEADLESS-COMMIT`
    log-only path is now a failure on a machine with a usable framebuffer.
    """
    s = w.Session(disk, virtio=False, keep=keep)
    shot = os.path.join(BUILD, "wayland-native-fbscanout.ppm")
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 150)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("no-DRM: kernel did not boot")
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        ready = s.serial.read_until(b"WAYLAND-READY", 180)
        transcript.append(ready)
        tail = s.serial.read_until(b"ferrum:/# ", 30)
        transcript.append(tail)
        allready = ready + tail
        if b"WAYLAND-NODRM" in allready:
            fail("no-DRM: compositor reported no display despite a usable "
                 "firmware framebuffer: " + repr(allready[-1500:]))
        if b"drm=0" not in allready:
            fail("no-DRM: WAYLAND-READY did not report drm=0")
        if b"scanout=fb" not in allready:
            fail("no-DRM: compositor did not select the firmware framebuffer")
        if b"WAYLAND-FBSCANOUT" not in allready:
            fail("no-DRM: missing WAYLAND-FBSCANOUT geometry line")
        print("  PASS native compositor presents on the firmware framebuffer")

        s.serial.send("run /disk/bin/wlclient-native --socket /run/wayland-0 --brief")
        out = s.serial.read_until(b"WL-NATIVE-DONE", 45)
        transcript.append(out)
        out += s.serial.read_until(b"ferrum:/# ", 20)
        transcript.append(out)
        if b"WL-BUFFER-RELEASE" not in out:
            fail("no-DRM: native client got no buffer release")
        if b"WAYLAND-HEADLESS-COMMIT" in out:
            fail("no-DRM: compositor fell back to headless commits")
        if b"WAYLAND-PRESENT mode=fb " not in out and b"WAYLAND-PRESENT mode=fb " not in allready:
            fail("no-DRM: no WAYLAND-PRESENT for the firmware framebuffer")
        if not re.search(rb"run: pid \d+ exited \(0\)", out):
            fail("no-DRM: native client did not exit 0")
        print("  PASS native configure/commit/release on the fb scanout, exit 0")

        s.qmp.screendump(shot)
        sw, sh, px = w.read_ppm(shot)
        if sw < 640 or sh < 480:
            fail(f"no-DRM: VBE screendump {sw}x{sh} too small")
        if len({px[i:i + 3] for i in range(0, min(len(px), 3 * 200000), 3 * 97)}) < 3:
            fail("no-DRM: VBE framebuffer has no desktop colour variation")
        print(f"  PASS firmware framebuffer carries the composited output ({sw}x{sh})")
        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("no-DRM: kernel panic in transcript")
    finally:
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep temp session dirs")
    args = ap.parse_args()

    if not os.path.exists(w.BIOS):
        print(f"missing {w.BIOS}; run make", file=sys.stderr)
        return 2
    lw.build_client()
    work = tempfile.mkdtemp(prefix="ferrum-wayland-native-disk-")
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = make_disk(work)
        print("== native ABI wl_shm compositor: DRM scanout + protocol + input ==")
        try:
            run_virtio(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"virtio: {exc}")
        print("== native no-DRM firmware-framebuffer scanout ==")
        try:
            run_headless(disk, transcript, args.keep)
        except Exception as exc:
            failures.append(f"no-DRM: {exc}")
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log: {LOG}")
        print("WAYLAND-NATIVE: FAIL")
        return 1
    print("  PASS native AF_UNIX/SCM_RIGHTS/memfd/mmap_fd/DRM/evdev/poll compositor")
    print("  PASS native wire client + real libwayland-client; QMP pixels; no-DRM fallback")
    print("  PASS native wl_data_device clipboard + DnD pipe payloads")
    print("  PASS native wl_subcompositor sync/stack/desync/destroy (QMP)")
    print("  PASS native xdg_popup/positioner, input-region inheritance, viewporter")
    print("  PASS native wl_touch honesty: QEMU tablet is not a multi-touch node")
    print(f"  log: {LOG}")
    print("WAYLAND-NATIVE: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
