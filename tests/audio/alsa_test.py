#!/usr/bin/env python3
"""FerrumOS ALSA UAPI + real libasound end-to-end test.

Boots the BIOS image on q35 with an Intel HDA controller whose output is
captured by QEMU's WAV backend, then runs a normal dynamically linked Linux
program (`tests/audio/alsa_probe.c`) linked against the host's real
`libasound.so.2` through the FerrumOS Linux ABI.  The probe opens
`default`, selects S16_LE/48000/2 RW-interleaved, writes period-sized chunks
through `SNDRV_PCM_IOCTL_WRITEI_FRAMES`, and drains.  The same binary reads and
writes `Master Playback Volume` through `SNDRV_CTL_IOCTL_ELEM_*`.

The QEMU WAV capture is the independent oracle:
  * 1 kHz at volume 100 and 440 Hz at volume 25 both appear at the correct
    frequency (not the 919/404 Hz a rate-confused stream would produce);
  * the 25% tone is measurably quieter than the 100% tone;
  * a 660 Hz tone at volume 0 is silent;
  * after the ALSA client closes, the native `/dev/audio` mixer still plays
    a 523 Hz tone (and an ALSA open while that mixer client is active fails
    with EBUSY);
  * while a native 1 kHz mixer client plays, `snd_pcm_readi` on
    `/dev/snd/pcmC0D0c` records real samples; the raw file extracted from the
    guest FFS2 image contains 1 kHz (not a zero buffer, not 919 Hz).

A second boot without `intel-hda` proves `/dev/snd/controlC0` and
`/dev/snd/pcmC0D0p` are absent (the timer node remains) and the probe fails
cleanly at open.

Usage:
    tests/audio/alsa_test.py
"""

from __future__ import annotations

import argparse
import array
import glob
import json
import math
import os
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
WAV = os.path.join(BUILD, "audio-alsa.wav")
LOG = os.path.join(BUILD, "audio-alsa-test.log")
LIVE_LOG = os.path.join(BUILD, "audio-alsa-serial.log")
PROMPT = b"ferrum:/# "

PROBE_SRC = os.path.join(ROOT, "tests", "audio", "alsa_probe.c")
CONF_SRC = os.path.join(ROOT, "tests", "audio", "alsa-min.conf")


class Fail(Exception):
    pass


def connect_unix(path: str, timeout: float) -> socket.socket:
    end = time.time() + timeout
    while time.time() < end:
        try:
            s = socket.socket(socket.AF_UNIX)
            s.connect(path)
            return s
        except OSError:
            time.sleep(0.05)
    raise Fail(f"unix socket did not appear: {path}")


class Serial:
    def __init__(self, sock, log=None):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""
        self.log = log

    def _recv(self, chunk: bytes):
        if self.log is not None:
            self.log.write(chunk)
            self.log.flush()

    def read_until(self, needle: bytes, timeout: float = 120.0) -> bytes:
        end = time.time() + timeout
        while time.time() < end:
            idx = self.buf.find(needle)
            if idx >= 0:
                out = self.buf[: idx + len(needle)]
                self.buf = self.buf[idx + len(needle):]
                return out
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                self._recv(chunk)
                self.buf += chunk
        out = self.buf
        self.buf = b""
        return out

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")


class QMP:
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(True)
        self.buf = bytearray()
        greet = self._read_json(10)
        if "QMP" not in greet:
            raise Fail(f"bad QMP greeting: {greet!r}")
        self.cmd("qmp_capabilities")

    def _read_json(self, timeout=10.0):
        end = time.time() + timeout
        while True:
            idx = self.buf.find(b"\n")
            if idx >= 0:
                line = bytes(self.buf[:idx]).strip()
                del self.buf[: idx + 1]
                if not line:
                    continue
                try:
                    return json.loads(line)
                except ValueError:
                    continue
            r, _, _ = select.select([self.sock], [], [], 0.2)
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    raise Fail("qmp closed")
                self.buf += chunk
            if time.time() > end:
                raise Fail(f"qmp timeout: {bytes(self.buf)!r}")

    def cmd(self, name, args=None):
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.sendall(json.dumps(msg).encode() + b"\n")
        while True:
            resp = self._read_json(10)
            if "error" in resp:
                raise Fail(f"qmp {name}: {resp['error']}")
            if "return" in resp:
                return resp["return"]


class Session:
    def __init__(self, image: str, audio: bool, wav: str | None):
        base = os.environ.get("TEST_TMPDIR") or "/tmp"
        self.dir = tempfile.mkdtemp(prefix="ferrum-alsa-", dir=base)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.stderr_path = os.path.join(
            BUILD, "audio-alsa-qemu.stderr" if audio else "audio-alsa-fallback-qemu.stderr")
        self.image = image
        self.audio = audio
        self.wav = wav
        self.proc = None
        self.serial = None
        self.qmp = None
        self.stderr = None
        self.live = None

    def start(self):
        env = dict(os.environ)
        env["QEMU_SLOTS"] = "1"
        env["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + ":" + env.get("PATH", "")
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
            "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-nic", "none",
            "-drive", f"file={self.image},format=raw,if=ide",
        ]
        if self.audio:
            cmd += [
                "-audiodev", f"wav,id=snd0,path={self.wav}",
                "-device", "intel-hda",
                "-device", "hda-duplex,audiodev=snd0,use-timer=off",
            ]
        self.stderr = open(self.stderr_path, "wb")
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=self.stderr, env=env)
        live = open(LIVE_LOG, "ab")
        live.write(b"\n===== serial %s =====\n" % (b"audio" if self.audio else b"fallback"))
        live.flush()
        self.live = live
        self.serial = Serial(connect_unix(self.serial_path, 30), live)
        self.qmp = QMP(connect_unix(self.qmp_path, 5))

    def shutdown(self):
        try:
            if self.qmp:
                self.qmp.cmd("quit")
        except Exception:
            pass
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.stderr:
            self.stderr.close()
            self.stderr = None
        if self.live:
            self.live.close()
            self.live = None

    def cleanup(self):
        self.shutdown()
        shutil.rmtree(self.dir, ignore_errors=True)


def find_lib(name_glob: str) -> str | None:
    for base in ("/usr/lib/x86_64-linux-gnu", "/lib/x86_64-linux-gnu",
                 "/usr/lib64", "/lib64"):
        for path in glob.glob(os.path.join(base, name_glob)):
            if os.path.isfile(path):
                return path
    return None


def build_probe() -> str:
    libasound = find_lib("libasound.so.2.0.0") or find_lib("libasound.so.2")
    if libasound is None:
        raise Fail("host libasound.so.2 not found")
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the libasound probe")
    out = os.path.join(BUILD, "alsa-probe")
    subprocess.run(
        ["gcc", "-O2", "-o", out, PROBE_SRC, libasound, "-lm"],
        check=True,
    )
    return out


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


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
        (probe, "/bin/alsa-probe"),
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


def run_audio_boot(disk: str, transcript: list[bytes]) -> list[str]:
    failures: list[str] = []
    s = Session(disk, audio=True, wav=WAV)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("alsa: kernel did not boot")
        for marker in (b"hda: Intel HDA", b"hda: /dev/audio ready",
                       b"alsa: /dev/snd/controlC0 + pcmC0D0p + pcmC0D0c + timer ready",
                       b"pcmC0D0c is a sink-monitor loopback"):
            if marker not in boot:
                failures.append(f"alsa: boot log missing {marker.decode()}")
        if b"unusable" in boot:
            failures.append("alsa: HDA bring-up reported unusable")

        def run(cmd: str, marker: bytes, timeout: float = 180.0) -> bytes:
            s.serial.send(cmd)
            out = s.serial.read_until(marker, timeout)
            tail = s.serial.read_until(PROMPT, 30)
            transcript.append(out + tail)
            return out + tail

        out = run("linux-dyn /disk/bin/alsa-probe ctl", b"ALSA-CTL-OK")
        for marker in (b"ALSA-CTL-CARD id=FERRUM name=Ferrum HDA mixer=Ferrum Mixer",
                       b"ALSA-CTL-LIST count=2",
                       b"ALSA-CTL-ELEM numid=1 name=Master Playback Volume count=2 min=0 max=100",
                       b"ALSA-CTL-SWITCH numid=2 count=2 min=0 max=1",
                       b"ALSA-CTL-SWITCH-READ l=1 r=1",
                       b"ALSA-CTL-SWITCH-MUTED l=0 r=0",
                       b"ALSA-CTL-READ l=100 r=100",
                       b"ALSA-CTL-WRITE volume=100",
                       b"ALSA-CTL-READBACK l=100 r=100",
                       b"ALSA-CTL-OK"):
            if marker not in out:
                failures.append(f"alsa: ctl missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("alsa: ctl probe did not exit 0")

        out = run("linux-dyn /disk/bin/alsa-probe timer", b"ALSA-TIMER-OK")
        if b"resolution=1000000" not in out:
            failures.append("alsa: timer resolution is not 1 ms")

        out = run("linux-dyn /disk/bin/alsa-probe play 1000 1200 100",
                  b"ALSA-PROBE-OK")
        for marker in (b"ALSA-PROBE-OPEN-OK", b"ALSA-PROBE-HW rate=48000 channels=2",
                       b"format=S16_LE access=RW_INTERLEAVED period=2048 buffer=32768",
                       b"ALSA-PROBE-POLL-OK", b"ALSA-PROBE-WRITE-OK frames=57600",
                       b"ALSA-PROBE-DRAIN-OK", b"ALSA-PROBE-OK"):
            if marker not in out:
                failures.append(f"alsa: 1 kHz run missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("alsa: 1 kHz probe did not exit 0")

        out = run("linux-dyn /disk/bin/alsa-probe play 440 1200 25",
                  b"ALSA-PROBE-OK")
        for marker in (b"ALSA-CTL-WRITE volume=25", b"ALSA-CTL-READBACK l=25 r=25",
                       b"ALSA-PROBE-WRITE-OK frames=57600", b"ALSA-PROBE-DRAIN-OK"):
            if marker not in out:
                failures.append(f"alsa: 440 Hz run missing {marker.decode()}")

        out = run("linux-dyn /disk/bin/alsa-probe play 660 800 0",
                  b"ALSA-PROBE-OK")
        for marker in (b"ALSA-CTL-WRITE volume=0", b"ALSA-CTL-READBACK l=0 r=0",
                       b"ALSA-PROBE-WRITE-OK frames=38400"):
            if marker not in out:
                failures.append(f"alsa: 660 Hz mute run missing {marker.decode()}")

        # Restore the master volume, then prove the native mixer still owns a
        # released stream and that an ALSA open is refused while it is active.
        out = run("linux-dyn /disk/bin/alsa-probe ctl", b"ALSA-CTL-OK")
        if b"ALSA-CTL-WRITE volume=100" not in out:
            failures.append("alsa: volume restore failed")

        # Monitor capture: a native software-mixer client plays 1 kHz while the
        # real libasound capture path reads pcmC0D0c.  Capture must not steal
        # playback ownership from the mixer.
        s.serial.send("spawn /bin/audiotone 1000 20000 2 48000 12000 100 100 0 0")
        cap_start = s.serial.read_until(b"AUDIOTONE-CLIENT", 60)
        cap_start += s.serial.read_until(b"\n", 5)
        transcript.append(cap_start)
        if b"AUDIOTONE-CLIENT" not in cap_start:
            failures.append("alsa: capture tone client did not start")
        out = run("linux-dyn /disk/bin/alsa-probe capture 1000 1500 /disk/alsa-cap.raw",
                  b"ALSA-CAPTURE-OK", 240)
        for marker in (b"ALSA-CAPTURE-INFO id=FerrumHDA name=Ferrum HDA PCM stream=1",
                       b"ALSA-CAPTURE-HW rate=48000 channels=2 format=S16_LE",
                       b"ALSA-CAPTURE-WRITE-OK frames=72000 path=/disk/alsa-cap.raw",
                       b"ALSA-CAPTURE-STATS frames=72000", b"ALSA-CAPTURE-OK frames=72000"):
            if marker not in out:
                failures.append(f"alsa: capture missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("alsa: capture probe did not exit 0")
        cap_done = b""
        if b"AUDIOTONE-OK" not in out:
            cap_done = s.serial.read_until(b"AUDIOTONE-OK", 360)
            transcript.append(cap_done)
        if b"AUDIOTONE-OK" not in out + cap_done:
            failures.append("alsa: capture tone client did not finish")

        s.serial.send("spawn /bin/audiotone 523 60000 2 48000 12000 100 100 0 0")
        out = s.serial.read_until(b"AUDIOTONE-CLIENT", 60)
        tail = s.serial.read_until(b"\n", 5)
        transcript.append(out + tail)
        if b"AUDIOTONE-CLIENT" not in out + tail:
            failures.append("alsa: mixer client did not start")
        s.serial.send("linux-dyn /disk/bin/alsa-probe probe")
        busy = s.serial.read_until(b"ALSA-PROBE-OPEN-FAIL", 120)
        busy += s.serial.read_until(PROMPT, 30)
        transcript.append(busy)
        if b"ALSA-PROBE-OPEN-FAIL" not in busy:
            failures.append("alsa: second PCM open did not fail")
        elif b"err=-16" not in busy and b"Device or resource busy" not in busy:
            failures.append(f"alsa: second PCM open failed with the wrong errno: {busy[-200:]!r}")
        if b"AUDIOTONE-OK" in busy:
            done = b""
        else:
            done = s.serial.read_until(b"AUDIOTONE-OK", 360)
        transcript.append(done)
        if b"AUDIOTONE-OK" not in busy + done:
            failures.append("alsa: mixer client did not finish")

        time.sleep(0.5)
        s.serial.send("shutdown")
        try:
            s.proc.wait(30)
        except subprocess.TimeoutExpired:
            failures.append("alsa: guest did not shut down")
            s.qmp.cmd("quit")
        if s.stderr:
            s.stderr.close()
            s.stderr = None
    except Exception as exc:
        failures.append(f"alsa: {exc}")
    finally:
        if s.proc and s.proc.poll() is None:
            s.shutdown()
        s.cleanup()
    return failures


def run_fallback(disk: str, transcript: list[bytes]) -> list[str]:
    failures: list[str] = []
    s = Session(disk, audio=False, wav=None)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("fallback: kernel did not boot")
        if b"hda: Intel HDA" in boot or b"/dev/audio ready" in boot:
            failures.append("fallback: audio driver logged without the device")
        s.serial.send("ls /dev/snd")
        out = s.serial.read_until(PROMPT, 30)
        transcript.append(out)
        if b"timer" not in out:
            failures.append("fallback: /dev/snd/timer is absent")
        if b"controlC0" in out or b"pcmC0D0p" in out or b"pcmC0D0c" in out:
            failures.append("fallback: ALSA control/PCM node exists without HDA")
        s.serial.send("linux-dyn /disk/bin/alsa-probe ctl")
        out = s.serial.read_until(PROMPT, 180)
        transcript.append(out)
        if b"ALSA-CTL-OPEN-FAIL" not in out:
            failures.append("fallback: ctl probe did not fail at open")
        if b"ALSA-CTL-OK" in out:
            failures.append("fallback: ctl probe unexpectedly succeeded")
        s.serial.send("linux-dyn /disk/bin/alsa-probe capture 1000 100 /dev/null")
        out = s.serial.read_until(PROMPT, 180)
        transcript.append(out)
        if b"ALSA-CAPTURE-OPEN-FAIL" not in out:
            failures.append("fallback: capture probe did not fail at open")
        s.serial.send("shutdown")
        try:
            s.proc.wait(30)
        except subprocess.TimeoutExpired:
            failures.append("fallback: guest did not shut down")
            s.qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"fallback: {exc}")
    finally:
        if s.proc and s.proc.poll() is None:
            s.shutdown()
        s.cleanup()
    return failures


def extract_ffs2(disk: str, dest: str) -> str:
    """Extract the second MBR partition (FFS2) from a hybrid FerrumOS image."""
    with open(disk, "rb") as f:
        mbr = f.read(512)
    if len(mbr) != 512 or mbr[510:512] != b"\x55\xaa":
        raise Fail(f"{disk}: no MBR signature")
    ent = mbr[446 + 16:446 + 32]
    lba = int.from_bytes(ent[8:12], "little")
    count = int.from_bytes(ent[12:16], "little")
    if lba <= 0 or count <= 0:
        raise Fail(f"{disk}: no FFS2 partition entry")
    if lba % 2048 or count % 2048:
        raise Fail(f"{disk}: FFS2 extents are not MiB aligned (lba={lba} count={count})")
    subprocess.run(
        ["dd", f"if={disk}", f"of={dest}", "bs=1M", f"skip={lba // 2048}",
         f"count={count // 2048}", "conv=sparse", "status=none"],
        check=True,
    )
    return dest


def analyse_raw_capture(path: str, expected: float) -> tuple[list[str], dict]:
    failures: list[str] = []
    metrics: dict = {}
    try:
        if not os.path.exists(path):
            raise Fail(f"missing extracted capture {path}")
        data = open(path, "rb").read()
        if len(data) < 4 * 48000 // 2:
            raise Fail(f"{path}: only {len(data)} bytes")
        if len(data) % 4:
            failures.append(f"capture: raw size {len(data)} is not stereo S16 frames")
        samples = array.array("h")
        samples.frombytes(data[: len(data) & ~3])
        if sys.byteorder != "little":
            samples.byteswap()
        freqs = [expected, 919.0, 523.0, 440.0]
        windows = window_bands(samples, 48000, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(abs(v) for v in samples[::97])
        mean = sum(abs(v) for v in samples[::97]) / max(len(samples[::97]), 1)
        wrong = same_window_ratio(windows, expected, 919.0) if expected != 919.0 else 0.0
        metrics = {
            "path": path,
            "bytes": len(data),
            "frames": len(samples) // 2,
            "peak": peak,
            "mean": mean,
            "p_expected": peaks[expected],
            "p_919": peaks[919.0],
            "p_523": peaks[523.0],
            "wrong_ratio": wrong,
        }
        print(
            f"  capture {path}: {len(data)} bytes, {len(samples)//2} frames, "
            f"peak={peak} mean={mean:.1f} p{int(expected)}={peaks[expected]:.0f} "
            f"p919={peaks[919.0]:.0f} ratio={wrong:.1f}"
        )
        if peak < 500:
            failures.append(f"capture: peak {peak} is too small (fake/zero input?)")
        if mean < 100:
            failures.append(f"capture: mean |sample| {mean:.1f} is too small")
        if peaks[expected] <= 0:
            failures.append(f"capture: {expected:.0f} Hz tone is missing")
        if wrong < 8.0:
            failures.append(
                f"capture: {expected:.0f} Hz tone looks rate-confused ({wrong:.1f})")
        if peaks[523.0] > peaks[expected] * 0.25:
            failures.append("capture: unexpected 523 Hz component dominates")
    except Fail as exc:
        failures.append(f"capture: {exc}")
    return failures, metrics


def parse_wav(path: str) -> dict:
    data = open(path, "rb").read()
    if len(data) < 44 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        raise Fail(f"{path}: not a RIFF/WAVE file")
    pos = 12
    fmt = None
    payload = None
    while pos + 8 <= len(data):
        cid = data[pos:pos + 4]
        size = struct.unpack("<I", data[pos + 4:pos + 8])[0]
        body = data[pos + 8:pos + 8 + size]
        if cid == b"fmt " and len(body) >= 16:
            fmt = struct.unpack("<HHIIHH", body[:16])
        elif cid == b"data":
            payload = body
            break
        pos += 8 + size + (size & 1)
    if fmt is None or payload is None:
        raise Fail(f"{path}: missing fmt/data chunk")
    tag, channels, rate, byte_rate, align, bits = fmt
    if tag != 1:
        raise Fail(f"{path}: format tag {tag}, want PCM (1)")
    if channels != 2 or bits != 16:
        raise Fail(f"{path}: {channels}ch/{bits}bit, want 2ch/16bit")
    if align != channels * bits // 8 or rate < 8000 or rate > 192000:
        raise Fail(f"{path}: implausible fmt {fmt}")
    if len(payload) < 4 * rate:
        raise Fail(f"{path}: only {len(payload)} data bytes")
    samples = array.array("h")
    samples.frombytes(payload[: len(payload) & ~3])
    if sys.byteorder != "little":
        samples.byteswap()
    return {
        "path": path,
        "size": len(data),
        "channels": channels,
        "rate": rate,
        "bits": bits,
        "data_bytes": len(payload),
        "samples": samples,
    }


def goertzel(values, start: int, n: int, freq: float, rate: int,
             stride: int = 2, ch: int = 0) -> float:
    w = 2.0 * math.pi * freq / rate
    c = 2.0 * math.cos(w)
    s1 = 0.0
    s2 = 0.0
    idx = start * stride + ch
    for _ in range(n):
        s0 = values[idx] + c * s1 - s2
        s2 = s1
        s1 = s0
        idx += stride
    return s1 * s1 + s2 * s2 - c * s1 * s2


def window_bands(samples, rate: int, freqs: list[float]) -> list[dict]:
    win = max(1024, int(rate * 0.20))
    hop = max(512, int(rate * 0.10))
    total = len(samples) // 2
    out = []
    start = 0
    while start + win <= total:
        e = {}
        for f in freqs:
            e[f] = max(goertzel(samples, start, win, f, rate, 2, 0),
                       goertzel(samples, start, win, f, rate, 2, 1))
        out.append({"start": start, "e": e})
        start += hop
    return out


def band_peaks(windows: list[dict], freqs: list[float]) -> dict:
    return {f: max(w["e"][f] for w in windows) for f in freqs}


def same_window_ratio(windows: list[dict], target: float, wrong: float) -> float:
    best = max(windows, key=lambda w: w["e"][target])
    return math.sqrt(best["e"][target] / max(best["e"][wrong], 1e-9))


def analyse_wav() -> tuple[list[str], dict]:
    failures: list[str] = []
    metrics = {}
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
        freqs = [1000.0, 440.0, 660.0, 523.0, 919.0, 404.0]
        windows = window_bands(samples, rate, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(max(abs(v) for v in samples[::97]), 0)
        ratio = math.sqrt(peaks[1000.0] / max(peaks[440.0], 1e-9))
        mute = math.sqrt(peaks[660.0] / max(peaks[1000.0], 1e-9))
        mixer = math.sqrt(peaks[523.0] / max(peaks[1000.0], 1e-9))
        # Rate-confusion is measured in the strongest steady-state window for
        # each tone: taking the maximum of the wrong bin over every window
        # would pick up the onset/offset leakage of a quiet 25% tone.
        wrong1000 = same_window_ratio(windows, 1000.0, 919.0)
        wrong440 = same_window_ratio(windows, 440.0, 404.0)
        metrics = {
            "peak": peak,
            "p1000": peaks[1000.0],
            "p440": peaks[440.0],
            "p660": peaks[660.0],
            "p523": peaks[523.0],
            "volume_ratio": ratio,
            "mute_ratio": mute,
            "mixer_ratio": mixer,
            "wrong1000": wrong1000,
            "wrong440": wrong440,
        }
        print(
            "  bands: 1k={:.0f} 440={:.0f} 660={:.0f} 523={:.0f}; "
            "peak={} volume_ratio={:.2f} mute_ratio={:.3f} mixer_ratio={:.2f}".format(
                peaks[1000.0], peaks[440.0], peaks[660.0], peaks[523.0],
                peak, ratio, mute, mixer))
        print("  rate-confusion ratios: 1k/919={:.1f} 440/404={:.1f}".format(
            wrong1000, wrong440))
        if peak < 500:
            failures.append("wav: payload peak is too small")
        if peaks[1000.0] <= 0 or peaks[440.0] <= 0:
            failures.append("wav: missing 1 kHz or 440 Hz ALSA tone")
        if ratio < 2.0:
            failures.append(
                f"wav: volume 25 tone is only {ratio:.2f}x quieter than 100")
        if mute > 0.10:
            failures.append(f"wav: volume-0 660 Hz tone is audible (ratio {mute:.3f})")
        if mixer < 0.05:
            failures.append(f"wav: native mixer 523 Hz tone is missing (ratio {mixer:.3f})")
        if wrong1000 < 8.0:
            failures.append(f"wav: 1 kHz tone looks rate-confused ({wrong1000:.1f})")
        if wrong440 < 8.0:
            failures.append(f"wav: 440 Hz tone looks rate-confused ({wrong440:.1f})")
    except Fail as exc:
        failures.append(f"wav: {exc}")
    return failures, metrics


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
    with open(LIVE_LOG, "wb"):
        pass
    base = os.environ.get("TEST_TMPDIR") or "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-alsa-work-", dir=base)
    transcript: list[bytes] = []
    failures: list[str] = []
    metrics: dict = {}
    try:
        disk = prepare_disk(work)
        failures += run_audio_boot(disk, transcript)
        wav_fail, metrics = analyse_wav()
        failures += wav_fail
        fs_img = extract_ffs2(disk, os.path.join(work, "guest-fs.img"))
        raw = os.path.join(work, "alsa-cap.raw")
        subprocess.run([build_hostfs(), "--image", fs_img, "--get",
                        "/alsa-cap.raw", raw], check=True,
                       stdout=subprocess.DEVNULL)
        cap_fail, cap_metrics = analyse_raw_capture(raw, 1000.0)
        failures += cap_fail
        metrics["capture"] = cap_metrics
        failures += run_fallback(disk, transcript)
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
        else:
            print(f"  work kept at {work}")

    print("FerrumOS ALSA UAPI + real libasound test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        if os.path.exists(WAV):
            print(f"  WAV kept at {WAV} ({os.path.getsize(WAV)} bytes)")
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS /dev/snd/controlC0 + pcmC0D0p + timer, ALSA UAPI ioctls")
    print("  PASS real libasound.so.2 client through the Linux ABI (default -> hw:0)")
    print("  PASS S16_LE/48000/2 RW-interleaved, 2048-frame periods, 32768-frame ring")
    print("  PASS PCM WRITEI_FRAMES reaches the HDA DMA engine (QEMU WAV capture)")
    print("  PASS Master Playback Volume: 100 -> 25 is audibly quieter, 0 is silent")
    print("  PASS 1 kHz/440 Hz are not rate-confused (919/404 Hz absent)")
    print("  PASS /dev/snd/pcmC0D0c monitor capture: real 1 kHz samples via snd_pcm_readi")
    print("  PASS captured raw file extracted from FFS2, nonzero and not rate-confused")
    print("  PASS ALSA release restores the native /dev/audio mixer (523 Hz)")
    print("  PASS second PCM open while the mixer is active fails EBUSY")
    print("  PASS no HDA: control/PCM nodes absent, timer present, probe fails open")
    print("  RESULT: PASS")
    print(f"  metrics: {metrics}")
    print(f"  wav: {WAV} ({os.path.getsize(WAV)} bytes)")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
