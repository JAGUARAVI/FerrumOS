#!/usr/bin/env python3
"""FerrumOS ALSA mmap PCM end-to-end test.

Boots the BIOS image on q35 with an Intel HDA controller whose output is
captured by QEMU's WAV backend, then runs a normal dynamically linked Linux
program (`tests/audio/mmap_probe.c`) linked against the host's real
`libasound.so.2` through the FerrumOS Linux ABI.

The probe opens `default`, negotiates `SND_PCM_ACCESS_MMAP_INTERLEAVED`, and
writes a 1 kHz tone through `snd_pcm_mmap_writei` — libasound maps the kernel
DMA ring, the read-only status page and the read/write control page, writes
the samples straight into the shared ring and advances appl_ptr.  This is the
zero-copy path: no `copy_from_user` in the sample path.

The QEMU WAV capture is the independent oracle:
  * the mmap-written 1 kHz tone appears at 1 kHz (not 919 Hz, the rate-confused
    frequency) with a real payload amplitude;
  * a second 880 Hz run proves the mapping is re-used across opens after the
    first client closes.

Usage:
    tests/audio/mmap_test.py
    tests/audio/mmap_test.py --keep
"""

from __future__ import annotations

import argparse
import array
import glob
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from alsa_test import (  # noqa: E402
    BIOS,
    BUILD,
    FS_BASE,
    KERNEL,
    Fail,
    Session,
    build_hostfs,
    extract_ffs2,
    find_lib,
    goertzel,
    parse_wav,
    window_bands,
    band_peaks,
    same_window_ratio,
)

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
PROBE_SRC = os.path.join(ROOT, "tests", "audio", "mmap_probe.c")
CONF_SRC = os.path.join(ROOT, "tests", "audio", "alsa-min.conf")
WAV = os.path.join(BUILD, "audio-mmap.wav")
LOG = os.path.join(BUILD, "audio-mmap-test.log")
PROMPT = b"ferrum:/# "

METRICS: dict = {}


def build_probe() -> str:
    libasound = find_lib("libasound.so.2.0.0") or find_lib("libasound.so.2")
    if libasound is None:
        raise Fail("host libasound.so.2 not found")
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the mmap probe")
    out = os.path.join(BUILD, "mmap-probe")
    subprocess.run(
        ["gcc", "-O2", "-o", out, PROBE_SRC, libasound, "-lm"],
        check=True,
    )
    return out


def prepare_disk(work: str) -> str:
    probe = build_probe()
    libasound = find_lib("libasound.so.2.0.0") or find_lib("libasound.so.2")
    libm = find_lib("libm.so.6")
    libc = find_lib("libc.so.6")
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    if not libm or not libc or not os.path.exists(ld_so):
        raise Fail("host glibc runtime (libm/libc/ld.so) not found")
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    for host, guest in (
        (probe, "/bin/mmap-probe"),
        (libasound, "/lib/libasound.so.2"),
        (libm, "/lib/libm.so.6"),
        (libc, "/lib/libc.so.6"),
        (ld_so, "/lib64/ld-linux-x86-64.so.2"),
        (CONF_SRC, "/etc/alsa-min.conf"),
    ):
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    subprocess.run(
        [
            sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
            "--stage1", os.path.join(BUILD, "stage1.bin"),
            "--stage2", os.path.join(BUILD, "stage2.bin"),
            "--kernel", KERNEL, "--fs", fs, "--out", disk,
        ],
        check=True, stdout=subprocess.DEVNULL,
    )
    return disk


def run_boot(disk: str, transcript: list[bytes]) -> list[str]:
    failures: list[str] = []
    s = Session(disk, audio=True, wav=WAV)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("mmap: kernel did not boot")
        for marker in (b"hda: Intel HDA", b"hda: /dev/audio ready",
                       b"alsa: /dev/snd/controlC0 + pcmC0D0p"):
            if marker not in boot:
                failures.append(f"mmap: boot log missing {marker.decode()}")

        def run(cmd: str, marker: bytes, timeout: float = 240.0) -> bytes:
            s.serial.send(cmd)
            out = s.serial.read_until(marker, timeout)
            tail = s.serial.read_until(PROMPT, 30)
            transcript.append(out + tail)
            return out + tail

        out = run("linux-dyn /disk/bin/mmap-probe mmap 1000 1200", b"ALSA-MMAP-OK")
        for marker in (
            b"ALSA-MMAP-PROBE-UID",
            b"ALSA-MMAP-ACCESS mmap=0 rw=0",
            b"ALSA-MMAP-HW access=0",
            b"ALSA-MMAP-RING period=2048 buffer=32768",
            b"ALSA-MMAP-AVAIL initial=32768",
            b"ALSA-MMAP-STATE after-prepare=2",
            b"ALSA-MMAP-STATE after-start=3",
            b"ALSA-MMAP-WRITE-OK frames=57600",
            b"ALSA-MMAP-DRAIN-OK",
            b"ALSA-MMAP-OK frames=57600",
        ):
            if marker not in out:
                failures.append(f"mmap: 1 kHz run missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("mmap: 1 kHz probe did not exit 0")

        out = run("linux-dyn /disk/bin/mmap-probe mmap 880 800", b"ALSA-MMAP-OK")
        for marker in (b"ALSA-MMAP-WRITE-OK frames=38400", b"ALSA-MMAP-DRAIN-OK"):
            if marker not in out:
                failures.append(f"mmap: 880 Hz run missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("mmap: 880 Hz probe did not exit 0")

        out = run("linux-dyn /disk/bin/mmap-probe rewind 1200",
                  b"ALSA-MMAP-REWIND-TEST-OK")
        for marker in (
            b"ALSA-MMAP-FILL ok=",
            b"ALSA-MMAP-REWINDABLE frames=",
            b"ALSA-MMAP-REWIND-OK frames=2048",
            b"ALSA-MMAP-AVAIL after-rewind",
            b"ALSA-MMAP-STATE before-rewrite=3",
            b"ALSA-MMAP-REWRITE-OK frames=2048",
            b"ALSA-MMAP-FORWARDABLE frames=",
            b"ALSA-MMAP-FORWARD-OK frames=2048",
            b"ALSA-MMAP-REWIND-TEST-OK",
        ):
            if marker not in out:
                failures.append(f"mmap: rewind run missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("mmap: rewind probe did not exit 0")

        # Period/buffer negotiation: every requested pair must come back as a
        # whole-period buffer the kernel actually programmed, and a one-period
        # write must drain at each size.
        out = run("linux-dyn /disk/bin/mmap-probe hwparams",
                  b"ALSA-MMAP-HWPARAMS-OK")
        for marker in (
            b"ALSA-MMAP-NEGOTIATED want=1024/8192",
            b"ALSA-MMAP-NEGOTIATED want=2048/16384",
            b"ALSA-MMAP-NEGOTIATED want=2048/32768",
            b"ALSA-MMAP-NEGOTIATED want=4096/32768",
            b"ALSA-MMAP-HWPARAMS-OK cases=4",
        ):
            if marker not in out:
                failures.append(f"mmap: negotiation missing {marker.decode()}")
        if out.count(b"ALSA-MMAP-NEGOTIATED-WRITE") != 4:
            failures.append("mmap: negotiation did not write at every size")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("mmap: hwparams probe did not exit 0")

        s.serial.send("shutdown")
        try:
            s.proc.wait(30)
        except subprocess.TimeoutExpired:
            failures.append("mmap: guest did not shut down")
            s.qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"mmap: {exc}")
    finally:
        if s.proc and s.proc.poll() is None:
            s.shutdown()
        s.cleanup()
    return failures


def analyse_wav() -> list[str]:
    failures: list[str] = []
    try:
        if not os.path.exists(WAV):
            raise Fail(f"missing {WAV}")
        info = parse_wav(WAV)
        print(
            f"  WAV {info['path']} {info['size']} bytes, "
            f"{info['channels']}ch/{info['bits']}bit {info['rate']} Hz, "
            f"{info['data_bytes']} data bytes"
        )
        samples = info["samples"]
        rate = info["rate"]
        freqs = [1000.0, 700.0, 880.0, 919.0, 851.0]
        windows = window_bands(samples, rate, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(max(abs(v) for v in samples[::97]), 0)
        wrong1000 = same_window_ratio(windows, 1000.0, 919.0)
        wrong880 = same_window_ratio(windows, 880.0, 851.0)
        METRICS.update({
            "peak": peak,
            "p1000": peaks[1000.0],
            "p700": peaks[700.0],
            "p880": peaks[880.0],
            "wrong1000": wrong1000,
            "wrong880": wrong880,
        })
        print(
            "  bands: 1k={:.0f} 700={:.0f} 880={:.0f}; peak={} "
            "rate-confusion 1k/919={:.1f} 880/851={:.1f}".format(
                peaks[1000.0], peaks[700.0], peaks[880.0], peak,
                wrong1000, wrong880))
        if peak < 500:
            failures.append("wav: payload peak is too small (silent mmap ring?)")
        if peaks[1000.0] <= 0 or peaks[880.0] <= 0:
            failures.append("wav: missing 1 kHz or 880 Hz mmap tone")
        if peaks[700.0] <= 0:
            failures.append("wav: rewound 700 Hz replacement tone is missing")
        if wrong1000 < 8.0:
            failures.append(f"wav: 1 kHz tone looks rate-confused ({wrong1000:.1f})")
        if wrong880 < 8.0:
            failures.append(f"wav: 880 Hz tone looks rate-confused ({wrong880:.1f})")
    except Fail as exc:
        failures.append(f"wav: {exc}")
    return failures


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if os.path.exists(WAV):
        os.unlink(WAV)
    base = os.environ.get("TEST_TMPDIR") or "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-mmap-work-", dir=base)
    transcript: list[bytes] = []
    failures: list[str] = []
    try:
        disk = prepare_disk(work)
        failures += run_boot(disk, transcript)
        failures += analyse_wav()
    except Exception as exc:
        failures.append(f"test: {exc}")
    finally:
        with open(LOG, "wb") as fh:
            fh.write(b"\n--- step ---\n".join(transcript))
        for t in transcript:
            sys.stdout.write(t.decode("utf-8", "replace"))
        print()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print("FerrumOS ALSA mmap PCM test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        if os.path.exists(WAV):
            print(f"  WAV kept at {WAV} ({os.path.getsize(WAV)} bytes)")
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS libasound negotiates SND_PCM_ACCESS_MMAP_INTERLEAVED")
    print("  PASS snd_pcm_mmap_writei into the shared DMA ring (zero copy)")
    print("  PASS 1 kHz and 880 Hz play with real amplitude and no rate confusion")
    print("  PASS snd_pcm_drain after an mmap stream")
    print("  RESULT: PASS")
    print(f"  metrics: {METRICS}")
    print(f"  wav: {WAV} ({os.path.getsize(WAV)} bytes)")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
