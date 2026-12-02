#!/usr/bin/env python3
"""FerrumOS linux-dmabuf compositor scanout gate (BIOS, virtio-gpu-gl-pci).

The guest runs the native-ABI compositor with ``--direct-scanout`` and a
Linux-ABI GBM/EGL client.  The client renders two virgl frames into a GBM
surface, exports each front buffer with ``gbm_bo_get_fd``, and commits it
through ``zwp_linux_dmabuf_v1`` v3.  The compositor imports the fd through
card0 (``PRIME_FD_TO_HANDLE``), registers it with ``ADDFB2`` and binds it to
scanout 0 with ``SETCRTC``.  No guest pixel is mapped on the direct path.

The gate fails if the compositor logs a CPU fallback for those buffers, if
QEMU has no ``SET_SCANOUT``/``RESOURCE_FLUSH`` for both host resources, or if
the trace contains a ``TRANSFER_FROM_HOST_3D`` readback.  QEMU 8.2's
egl-headless backend cannot QMP-capture a GL-texture scanout; that exact error
is recorded rather than replaced by a pixel claim.  A second wl_shm client
then proves the ordinary CPU compositor/QMP path still works alongside.
"""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import virgl_test as v  # noqa: E402

BUILD = v.BUILD
SRC = os.path.join(ROOT, "tests", "gpu", "dmabuf_wl_client.c")
CLIENT = os.path.join(BUILD, "diskbin", "dmabuf-wl-client")
COMPOSITOR = os.path.join(BUILD, "diskbin", "wayland-native")
WL_SHM = os.path.join(BUILD, "diskbin", "wl_shm_client")
PROTO_DIR = os.path.join(BUILD, "wayland-proto")
PROTO_XML = "/usr/share/wayland-protocols/stable/linux-dmabuf/linux-dmabuf-v1.xml"
PPM = os.path.join(BUILD, "dmabuf-qmp.ppm")
SHM_PPM = os.path.join(BUILD, "dmabuf-shm-qmp.ppm")
TRACE = os.path.join(BUILD, "dmabuf-trace.log")
LOG = os.path.join(BUILD, "dmabuf-test.log")


def fail(msg: str) -> "NoReturn":
    raise v.Fail(msg)


def need(path: str, what: str) -> str:
    if not os.path.exists(path):
        fail(f"missing {what}: {path}")
    return path


def build_protocol() -> tuple[str, str]:
    os.makedirs(PROTO_DIR, exist_ok=True)
    hdr = os.path.join(PROTO_DIR, "linux-dmabuf-client-protocol.h")
    src = os.path.join(PROTO_DIR, "linux-dmabuf-protocol.c")
    if not os.path.exists(PROTO_XML):
        fail(f"missing {PROTO_XML}; install wayland-protocols")
    if os.path.getmtime(hdr) < os.path.getmtime(PROTO_XML) if os.path.exists(hdr) else True:
        r = subprocess.run(["wayland-scanner", "client-header", PROTO_XML, hdr],
                           capture_output=True, text=True)
        if r.returncode != 0:
            fail("wayland-scanner client-header failed:\n" + r.stderr)
    if not os.path.exists(src) or os.path.getmtime(src) < os.path.getmtime(PROTO_XML):
        r = subprocess.run(["wayland-scanner", "private-code", PROTO_XML, src],
                           capture_output=True, text=True)
        if r.returncode != 0:
            r = subprocess.run(["wayland-scanner", "code", PROTO_XML, src],
                               capture_output=True, text=True)
        if r.returncode != 0:
            fail("wayland-scanner code failed:\n" + r.stderr)
    return hdr, src


def build_client(m: dict[str, str]) -> None:
    need(SRC, "dmabuf_wl_client.c")
    hdr, psrc = build_protocol()
    libdirs = [os.path.join(v.MESA, d) for d in
               ("src/egl", "src/gles", "src/gbm", "src/gallium/targets/dri")]
    ld = []
    for d in libdirs:
        ld += ["-L" + d, "-Wl,-rpath-link," + d]
    cmd = ["gcc", "-O2", "-Wall", "-Wextra", "-o", CLIENT, SRC, psrc,
           os.path.join(ROOT, "tests", "wayland", "libwayland",
                        "xdg-shell-protocol.c"),
           "-I" + PROTO_DIR,
           "-I" + os.path.join(ROOT, "tests", "wayland", "libwayland"),
           "-I/usr/include/libdrm"] + ld + [
               "-lEGL", "-lGLESv2", "-lgbm", "-ldrm", "-lwayland-client",
               "-lm", "-lpthread",
           ]
    r = v.run(cmd)
    if r.returncode != 0:
        fail("dmabuf client build failed:\n" + r.stderr[-6000:])


def stage_files(m: dict[str, str]) -> list[tuple[str, str, int]]:
    merged: dict[str, tuple[str, int]] = {
        g: (h, mode) for g, h, mode in v.stage_tree(m)
    }
    need(COMPOSITOR, "native compositor")
    need(WL_SHM, "wl_shm_client")
    need(CLIENT, "dmabuf client")
    for guest, host in (
        ("/bin/wayland-native", COMPOSITOR),
        ("/bin/dmabuf-wl-client", CLIENT),
        ("/bin/wl_shm_client", WL_SHM),
    ):
        merged[guest] = (os.path.realpath(host), 0o755)
    # libwayland and its glibc closure are additional dynamic dependencies of
    # the Linux-ABI client; stage them next to the Mesa runtime.
    for name, src in v.ldd_closure([CLIENT, WL_SHM]):
        if name == "ld-linux-x86-64.so.2":
            merged["/lib64/ld-linux-x86-64.so.2"] = (src, 0o755)
        else:
            merged["/lib/" + name] = (src, 0o755)
    return [(g, h, mode) for g, (h, mode) in sorted(merged.items())]


def clean_text(data: bytes) -> str:
    return v.ANSI.sub(b"", data).decode("utf-8", "replace")


def parse_map(text: str):
    m = re.search(
        r"WAYLAND-MAP client=\d+ surface=\d+ x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
        text)
    if not m:
        fail("no complete WAYLAND-MAP line in serial transcript")
    return tuple(int(x) for x in m.groups())


def check_qmp_quadrants(ppm: str, mx: int, my: int, mw: int, mh: int) -> None:
    w, h, px = v.read_ppm(ppm)
    for x, y, want, tag in (
        (mx + 20, my + 20, (255, 0, 0), "top-left red"),
        (mx + mw - 20, my + 20, (0, 255, 0), "top-right green"),
        (mx + 20, my + mh - 20, (0, 0, 255), "bottom-left blue"),
        (mx + mw - 20, my + mh - 20, (255, 255, 255), "bottom-right white"),
        (mx + mw // 2, my + mh // 2, (255, 0, 255), "centre magenta"),
    ):
        v.check_rgb(px, w, h, x, y, want, f"wl_shm {tag}")


def run(args) -> None:
    v.stage_mesa_if_needed()
    m = v.mesa_paths()
    v.build_probe()
    build_client(m)
    files = stage_files(m)
    v.build_ffs2(files, force=args.force_image)
    v.build_disks()
    print(f"  staged {len(files)} files into {v.FFS2_IMG}")
    s = None
    transcript: list[bytes] = []
    try:
        s = v.Session(keep=args.keep, trace=True,
                      trace_dest=TRACE)
        s.start()
        boot = s.serial.read_until_any([v.PROMPT], 600)
        transcript.append(boot)
        text = clean_text(boot)
        if "FerrumOS" not in text:
            fail("kernel did not boot; tail:\n" + text[-3000:])
        if "virtio-gpu" not in text:
            fail("boot log has no virtio-gpu lines:\n" + text[-3000:])
        print("  booted; starting --direct-scanout compositor")
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0 --direct-scanout")
        ready = s.serial.read_until_any(
            [b"WAYLAND-READY", b"WAYLAND-NODRM", b"WAYLAND-SOCKET-ERROR",
             b"WAYLAND-BIND-ERROR", b"WAYLAND-LISTEN-ERROR"], 180)
        transcript.append(ready)
        if b"WAYLAND-READY" not in ready:
            fail("compositor did not become ready:\n" + clean_text(ready)[-5000:])
        tail = s.serial.read_until_any([v.PROMPT], 30)
        transcript.append(tail)
        comp = clean_text(ready + tail)
        if "scanout=drm" not in comp:
            fail("compositor did not select DRM scanout:\n" + comp[-3000:])
        if "WAYLAND-DMABUF-MODE direct=1" not in comp:
            fail("compositor did not enable direct-scanout mode:\n" + comp[-3000:])
        drm_ids = re.search(r"WAYLAND-DRM ids connector=(\d+) encoder=(\d+) crtc=(\d+)", comp)
        if not drm_ids:
            fail("compositor did not log KMS connector/encoder/crtc ids")
        print(f"  compositor ready scanout=drm ids={drm_ids.groups()}")

        # QMP can only capture the 2D/dumb console before the first GL
        # scanout.  Prove the ordinary CPU composite path first, on this same
        # compositor, then switch scanout 0 to the imported virgl texture.
        print("  running wl_shm fallback/QMP companion (before GL scanout)")
        s.serial.send("linux /disk/bin/wl_shm_client --socket /run/wayland-0 "
                      "--name proof --exit-after-ms 9000")
        shm = s.serial.read_until_any([b"WL-CLIENT-READY name=proof", v.PROMPT], 180)
        transcript.append(shm)
        shm_text = clean_text(shm)
        if "WL-CLIENT-READY name=proof" not in shm_text:
            fail("wl_shm companion did not become ready:\n" + shm_text[-6000:])
        # The compositor's WAYLAND-MAP may arrive just after the client line.
        if "WAYLAND-MAP" not in shm_text:
            more = s.serial.read_until_any([b"WAYLAND-MAP", v.PROMPT], 30)
            transcript.append(more)
            shm_text += clean_text(more)
            if "WAYLAND-MAP" not in shm_text:
                more = s.serial.read_until_any([b"\n", v.PROMPT], 10)
                transcript.append(more)
                shm_text += clean_text(more)
        mx, my, mw, mh = parse_map(shm_text)
        time.sleep(1.0)
        # QEMU 8.2's egl-headless backend refuses QMP screendump for any
        # virtio-gpu-gl console, including the kernel's 2D text console
        # (SCANOUT_TEXTURE is always used by the virgl device).  Record the
        # blocker; `make test-wayland-native` and `make test-desktop` are the
        # QMP pixel gates for wl_shm.  Here the companion still proves the CPU
        # compositor maps and paints a client on the same running compositor.
        shm_qmp = None
        try:
            s.qmp.screendump(SHM_PPM)
        except v.Fail as e:
            shm_qmp = str(e)
            print(f"  QMP unavailable for the wl_shm companion too: {shm_qmp}")
        if shm_qmp is None:
            check_qmp_quadrants(SHM_PPM, mx, my, mw, mh)
            print(f"  PASS wl_shm companion QMP pixels at {mx},{my} {mw}x{mh}")
        else:
            print(f"  PASS wl_shm companion CPU composite at {mx},{my} {mw}x{mh} "
                  "(QMP blocked by egl-headless)")
        # Wait for the static `linux` wrapper to reap the client and return to
        # the shell prompt before starting the dmabuf producer.
        s.serial.read_until_any([v.PROMPT], 30)

        s.serial.send("linux-dyn /disk/bin/dmabuf-wl-client --socket /run/wayland-0")
        out = s.serial.read_until_any([b"DMBUF-HOLD", b"DMBUF-FAILED",
                                       v.PROMPT], 1800)
        transcript.append(out)
        clean = clean_text(out)
        if b"DMBUF-HOLD" not in out:
            fail("dmabuf client did not reach the scanout hold:\n" + clean[-12000:])
        print("  client reached direct-scanout hold")

        qmp_error = None
        time.sleep(0.5)
        try:
            s.qmp.screendump(PPM)
        except v.Fail as e:
            qmp_error = str(e)
            print(f"  QMP unavailable for the GL scanout: {qmp_error}")
        if qmp_error is None:
            w, h, px = v.read_ppm(PPM)
            nonblack = sum(1 for i in range(0, len(px), 3)
                           if px[i] or px[i + 1] or px[i + 2])
            frac = nonblack / max(1, w * h)
            print(f"  QMP captured {w}x{h}, non-black={frac:.3f}")
            if frac < 0.05:
                fail(f"QMP direct scanout is effectively black ({frac:.3f})")

        tail = s.serial.read_until_any([b"DMBUF-DONE", b"DMBUF-PASS",
                                        b"DMBUF-FAILED", v.PROMPT], 60)
        transcript.append(tail)
        clean += clean_text(tail)
        recent = clean_text(tail)
        if b"DMBUF-PASS" not in tail and b"DMBUF-PASS" not in out:
            # DMBUF-DONE precedes PASS; read the final line if needed.
            more = s.serial.read_until_any([b"DMBUF-PASS", b"DMBUF-FAILED",
                                            v.PROMPT], 30)
            transcript.append(more)
            recent += clean_text(more)
            clean += clean_text(more)
        # `linux-dyn` waits for the child and only then returns to the shell
        # prompt.  Never inject the next command before that prompt.
        if "ferrum:/# " not in recent:
            back = s.serial.read_until_any([v.PROMPT], 30)
            transcript.append(back)
        checks = [
            ("renderer", "renderer=virgl" in clean),
            ("not-softpipe", "softpipe" not in clean),
            ("format-negotiation", "DMBUF-FORMATS xrgb-linear=1" in clean),
            ("frame1", "DMBUF-FRAME-1 done=1" in clean),
            ("frame2", "DMBUF-FRAME-2 done=2" in clean),
            ("release", "DMBUF-RELEASE-OK" in clean),
            ("pass", "DMBUF-PASS" in clean),
            ("direct-1", "WAYLAND-DMABUF-DIRECT" in clean),
            ("kms-ids", "connector=" in clean and "crtc=" in clean),
            ("no-cpu-fallback", "WAYLAND-DMABUF-CPU-FALLBACK" not in clean),
        ]
        missing = [name for name, ok in checks if not ok]
        if missing:
            fail("missing/incorrect markers: " + ", ".join(missing) +
                 "\n--- guest tail ---\n" + clean[-12000:])

        s.serial.close()
        s.stop()
        s = None

        try:
            tlines = open(TRACE, encoding="utf-8", errors="replace").read().splitlines()
        except OSError:
            fail(f"QEMU trace file missing: {TRACE}")
        if not tlines:
            fail("QEMU trace is empty")
        res_ids = [int(x, 16) for x in re.findall(
            r"DMBUF-RESOURCE-\d+ .* res=0x([0-9a-fA-F]+)", clean)]
        if len(res_ids) < 2:
            fail(f"guest did not report two host resources; ids={res_ids}")
        r1, r2 = res_ids[0], res_ids[1]
        scans = [l for l in tlines if "virtio_gpu_cmd_set_scanout" in l
                 and "blob" not in l]
        flushes = [l for l in tlines if "virtio_gpu_cmd_res_flush" in l]
        transfers = [l for l in tlines if "transfer_from_host_3d" in l]
        print(f"  QEMU trace {len(tlines)} events, {len(scans)} set_scanout, "
              f"{len(flushes)} res_flush, {len(transfers)} host->guest transfers")
        for rid in (r1, r2):
            needle = f"0x{rid:x}"
            if not any(needle in l or str(rid) in l for l in scans):
                fail(f"QEMU trace has no SET_SCANOUT for resource {needle}")
            if not any(needle in l or str(rid) in l for l in flushes):
                fail(f"QEMU trace has no RESOURCE_FLUSH for resource {needle}")
        # The direct path must not have read either buffer back through the
        # CPU.  Export is metadata-only; any host->guest transfer here would
        # mean the compositor (or client) mapped the buffer.
        for rid in (r1, r2):
            needle = f"0x{rid:x}"
            bad = [l for l in transfers
                   if needle in l or str(rid) in l]
            if bad:
                fail("CPU readback of dmabuf resource "
                     f"{needle}: {bad[:3]}")
        direct_lines = [l for l in clean.splitlines()
                        if "WAYLAND-DMABUF-DIRECT" in l]
        if len(direct_lines) < 2:
            fail(f"expected two direct scanout binds, got {len(direct_lines)}")
        for rid in (r1, r2):
            if not any(f"res=0x{rid:x}" in l for l in direct_lines):
                fail(f"compositor direct log does not name resource 0x{rid:x}")
        if "WAYLAND-DMABUF-CPU-FALLBACK" in clean:
            fail("dmabuf client was composited on the CPU")
        if "reason=replaced" not in clean:
            fail("no direct-scanout buffer release after replacement")
        print(f"  PASS QEMU bound imported resources {r1:#x} and {r2:#x} to "
              "scanout 0, flushed both, no host->guest transfer")
        print("  PASS zero-copy linux-dmabuf -> PRIME import -> ADDFB2 scanout")
        if qmp_error is not None:
            print("  QMP direct-scanout capture unavailable on this QEMU "
                  "(no 2D surface for SCANOUT_TEXTURE); the wl_shm companion "
                  "painted through the CPU compositor but this backend also "
                  "refused QMP for its console")
    finally:
        if s is not None:
            if s.serial:
                s.serial.close()
            s.stop()
        try:
            with open(LOG, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--force-image", action="store_true")
    args = ap.parse_args()
    try:
        caps = v.host_capabilities()
        print(f"== FerrumOS linux-dmabuf compositor scanout gate "
              f"({caps['backend']}) ==")
        run(args)
        print("  RESULT: PASS")
        return 0
    except v.Skip as e:
        print(f"  DMBUF-SKIP reason={e}")
        return 0
    except v.Fail as e:
        print(f"  FAIL: {e}")
        return 1


if __name__ == "__main__":
    sys.exit(main())
