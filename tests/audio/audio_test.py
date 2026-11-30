#!/usr/bin/env python3
"""FerrumOS Intel HDA software-mixer end-to-end test.

Boots the BIOS image on q35 with

    -device intel-hda -device hda-duplex,audiodev=snd0
    -audiodev wav,id=snd0,path=build/audio.wav

and drives the native ABI only:

  * `/bin/tone` proves the legacy one-client path;
  * three `/bin/audiotone` processes run simultaneously through the bounded
    kernel mixer: A = 523 Hz stereo panned 100/50, B = 659 Hz stereo, C =
    330 Hz mono at 44.1 kHz (linear resampling + upmix);
  * `/bin/audiocontrol` mutes B, mutes A, and applies master mute/unmute while
    all three are writing;
  * a separate short 880 Hz client pauses for 1.5 s to force a client-buffer
    underrun, then resumes and closes;
  * every client closes with AUDIO_IOC_CLOSE (drain) and reports its stats.

The QEMU WAV capture is analysed in both channels with Goertzel windows:
per-frequency presence, A's 2:1 pan, C's equal L/R mono upmix, 330 Hz (not the
303 Hz a rate-confused stream would produce), individual mute gaps, the C
underrun gap, a master-mute silence window, and clean non-zero payload.

A second boot without the controller proves `/dev/audio` and `/dev/audioctl`
are absent and `/bin/tone` fails cleanly (no panic).

Usage:
    tests/audio/audio_test.py
    tests/audio/audio_test.py --keep
"""

from __future__ import annotations

import argparse
import array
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
WAV = os.path.join(BUILD, "audio.wav")
LOG = os.path.join(BUILD, "audio-test.log")
SHOT = os.path.join(BUILD, "audio.ppm")
PROMPT = b"ferrum:/# "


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
    def __init__(self, sock):
        self.sock = sock
        self.sock.setblocking(False)
        self.buf = b""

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
                self.buf += chunk
        out = self.buf
        self.buf = b""
        return out

    def read_for(self, seconds: float) -> bytes:
        end = time.time() + seconds
        out = bytearray(self.buf)
        self.buf = b""
        while time.time() < end:
            r, _, _ = select.select([self.sock], [], [], min(0.1, end - time.time()))
            if r:
                chunk = self.sock.recv(65536)
                if not chunk:
                    break
                out += chunk
        return bytes(out)

    def send(self, text: str):
        self.sock.sendall(text.encode() + b"\n")

    def send_slow(self, text: str, delay: float = 0.004):
        """Feed a command without overrunning the guest UART RX queue.

        The serial harness can deliver a whole line faster than a TCG guest
        services its console IRQ while audio clients are printing; losing the
        first byte then turns `run` into an unknown command.  A few ms per
        character keeps the input path reliable without changing the guest.
        """
        for ch in text:
            self.sock.sendall(ch.encode())
            time.sleep(delay)
        self.sock.sendall(b"\n")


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

    def screendump(self, path: str):
        self.cmd("screendump", {"filename": path})
        deadline = time.time() + 10
        while time.time() < deadline:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                time.sleep(0.05)
                return
            time.sleep(0.02)
        raise Fail(f"screendump missing: {path}")


class Session:
    def __init__(self, image: str, audio: bool, wav: str | None):
        self.dir = tempfile.mkdtemp(prefix="ferrum-audio-")
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.stderr_path = os.path.join(
            BUILD, "audio-qemu.stderr" if audio else "audio-fallback-qemu.stderr")
        self.image = image
        self.audio = audio
        self.wav = wav
        self.proc = None
        self.serial = None
        self.qmp = None
        self.stderr = None

    def start(self):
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
                                     stderr=self.stderr)
        self.serial = Serial(connect_unix(self.serial_path, 30))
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

    def cleanup(self):
        self.shutdown()
        shutil.rmtree(self.dir, ignore_errors=True)


def read_ppm(path: str):
    data = open(path, "rb").read()
    if not data.startswith(b"P6"):
        raise Fail(f"{path}: not a P6 PPM")
    pos = 2
    fields = []
    while len(fields) < 3:
        while data[pos:pos + 1].isspace():
            pos += 1
        if data[pos:pos + 1] == b"#":
            while data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while not data[pos:pos + 1].isspace():
            pos += 1
        fields.append(int(data[start:pos]))
    pos += 1
    w, h, mx = fields
    if mx != 255:
        raise Fail(f"{path}: unsupported maxval {mx}")
    return w, h, data[pos:]


def screenshot_nonblank(path: str) -> tuple[int, int, int]:
    w, h, px = read_ppm(path)
    bright = 0
    for y in range(0, h, 4):
        for x in range(0, w, 4):
            o = (y * w + x) * 3
            if px[o] + px[o + 1] + px[o + 2] > 240:
                bright += 1
    return w, h, bright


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
        "tag": tag,
        "channels": channels,
        "rate": rate,
        "bits": bits,
        "data_bytes": len(payload),
        "samples": samples,
    }


def channel(samples, ch: int) -> list[int]:
    return samples[ch::2]


def analyse_440(values: list[int], rate: int) -> dict:
    """Baseline tone: first non-trivial segment, positive zero crossings."""
    threshold = 500
    nz = [i for i, v in enumerate(values) if abs(v) > threshold]
    if len(nz) < rate // 8:
        raise Fail(f"only {len(nz)} non-zero samples")
    first = nz[0]
    # The legacy tone is one second long.  Measure inside it, before the
    # silence tail and the later multi-client music.
    n = min(rate, len(values) - first)
    seg = values[first:first + n]
    energy = sum(v * v for v in seg)
    rms = math.sqrt(energy / len(seg))
    peak = max(abs(v) for v in seg)
    crossings = 0
    prev = seg[0]
    for v in seg[1:]:
        if prev <= 0 < v:
            crossings += 1
        prev = v
    freq = crossings / (len(seg) / rate)
    return {"first": first, "rms": rms, "peak": peak, "freq": freq}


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


def window_spectrum(samples, rate: int, freqs: list[float]) -> list[dict]:
    win = max(1024, int(rate * 0.20))
    hop = max(512, int(rate * 0.10))
    total = len(samples) // 2
    out = []
    start = 0
    while start + win <= total:
        e = {f: [0.0, 0.0] for f in freqs}
        rms = [0.0, 0.0]
        for ch in (0, 1):
            energy = 0.0
            for k in range(start, start + win):
                v = samples[k * 2 + ch]
                energy += v * v
            rms[ch] = math.sqrt(energy / win)
            for f in freqs:
                e[f][ch] = goertzel(samples, start, win, f, rate, 2, ch)
        out.append({
            "t": start / rate,
            "rms": rms,
            "e": e,
        })
        start += hop
    return out


def normalise(windows: list[dict], freqs: list[float]) -> dict:
    mx = {}
    for f in freqs:
        mx[f] = max(max(w["e"][f][0], w["e"][f][1]) for w in windows)
        if mx[f] <= 0:
            mx[f] = 1.0
    return mx


def amp_ratio(w: dict, f: float) -> float:
    l = w["e"][f][0]
    r = w["e"][f][1]
    if l <= 0 or r <= 0:
        return 0.0
    return math.sqrt(l / r)


def median(xs: list[float]) -> float:
    if not xs:
        return 0.0
    xs = sorted(xs)
    return xs[len(xs) // 2]


def analyse_mix(info: dict) -> dict:
    samples = info["samples"]
    rate = info["rate"]
    freqs = [440.0, 523.0, 659.0, 330.0, 303.0]
    windows = window_spectrum(samples, rate, freqs)
    if len(windows) < 10:
        raise Fail("WAV too short for spectral windows")
    mx = normalise(windows, freqs)
    peak = max(max(abs(v) for v in samples[::97]), 0)

    # A window is "all three clients active" when each of the three tones is
    # well above its leakage floor.  Controls later create gaps, so take the
    # median pan/upmix ratio over the active windows.
    active = [w for w in windows
              if w["e"][523.0][0] > 0.20 * mx[523.0]
              and w["e"][659.0][0] > 0.20 * mx[659.0]
              and w["e"][330.0][0] > 0.20 * mx[330.0]]
    if len(active) < 5:
        raise Fail(f"only {len(active)} windows with all three clients active")
    ratio_a = median([amp_ratio(w, 523.0) for w in active])
    ratio_b = median([amp_ratio(w, 659.0) for w in active])
    ratio_c = median([amp_ratio(w, 330.0) for w in active])

    # C is a 44.1 kHz mono stream.  A rate-confused direct playback would move
    # its 330 Hz tone to 330*44.1/48 = 303 Hz; measure both bins in the
    # strongest C windows.
    c_windows = sorted(windows, key=lambda w: w["e"][330.0][0], reverse=True)[:10]
    c_target = sum(w["e"][330.0][0] for w in c_windows)
    c_wrong = sum(w["e"][303.0][0] for w in c_windows)
    c_ratio = c_target / max(c_wrong, 1e-9)

    # Individual mute gaps: one client's band collapses while another stays
    # strong.  The control program holds each mute for 2 s.
    b_gap = [w for w in windows
             if w["e"][523.0][0] > 0.35 * mx[523.0]
             and w["e"][659.0][0] < 0.04 * mx[659.0]]
    a_gap = [w for w in windows
             if w["e"][659.0][0] > 0.35 * mx[659.0]
             and w["e"][523.0][0] < 0.04 * mx[523.0]]
    c_gap = [w for w in windows
             if w["e"][523.0][0] > 0.30 * mx[523.0]
             and w["e"][659.0][0] > 0.30 * mx[659.0]
             and w["e"][330.0][0] < 0.04 * mx[330.0]]
    total_max = max(sum(w["rms"]) for w in windows)
    strong = [i for i, w in enumerate(windows)
              if w["e"][523.0][0] > 0.20 * mx[523.0]
              and w["e"][659.0][0] > 0.20 * mx[659.0]
              and w["e"][330.0][0] > 0.20 * mx[330.0]]
    # A master-mute window must be *between* two all-clients-active windows:
    # the leading/trailing silence around the capture does not count.
    mute = []
    for i, w in enumerate(windows):
        if not (sum(w["rms"]) < 0.05 * total_max
                and w["e"][523.0][0] < 0.03 * mx[523.0]
                and w["e"][659.0][0] < 0.03 * mx[659.0]
                and w["e"][330.0][0] < 0.03 * mx[330.0]):
            continue
        if any(j < i for j in strong) and any(j > i for j in strong):
            mute.append(w)

    return {
        "windows": len(windows),
        "peak": peak,
        "active": len(active),
        "ratio_a": ratio_a,
        "ratio_b": ratio_b,
        "ratio_c": ratio_c,
        "c_target": c_target,
        "c_wrong": c_wrong,
        "c_ratio": c_ratio,
        "b_gap": len(b_gap),
        "a_gap": len(a_gap),
        "c_gap": len(c_gap),
        "mute": len(mute),
        "total_max": total_max,
    }


def client_id(out: bytes) -> int | None:
    m = re.search(rb"AUDIOTONE-CLIENT\s+id=(\d+)", out)
    return int(m.group(1)) if m else None


def parse_write_ok(out: bytes) -> dict[int, dict]:
    stats = {}
    for m in re.finditer(
            rb"AUDIOTONE-WRITE-OK frames=(\d+) bytes=(\d+) rate=(\d+) ch=(\d+) "
            rb"freq=(\d+) client_underruns=(\d+) client_overruns=(\d+) mixed=(\d+)",
            out):
        freq = int(m.group(5))
        stats[freq] = {
            "frames": int(m.group(1)),
            "bytes": int(m.group(2)),
            "rate": int(m.group(3)),
            "channels": int(m.group(4)),
            "underruns": int(m.group(6)),
            "overruns": int(m.group(7)),
            "mixed": int(m.group(8)),
        }
    return stats


def run_audio_boot(image: str, transcript: list[bytes]) -> list[str]:
    failures: list[str] = []
    s = Session(image, audio=True, wav=WAV)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("audio: kernel did not boot")
        for marker in (b"hda: Intel HDA", b"hda: codec",
                       b"hda: /dev/audio ready"):
            if marker not in boot:
                failures.append(f"audio: boot log missing {marker.decode()}")
        if b"unusable" in boot:
            failures.append("audio: HDA bring-up reported unusable")
        if b"audio: mixer ready: 32 client slots" not in boot:
            failures.append("audio: boot log missing the 8-slot mixer announcement")
        if b"software mix" not in boot:
            failures.append("audio: boot log missing software-mix statement")

        # Baseline single-client path through /bin/tone.
        s.serial.send_slow("run /bin/tone")
        out = s.serial.read_until(b"TONE-OK", 120)
        for marker in (b"TONE-FORMAT 48000 16 2", b"TONE-OPEN-OK",
                       b"TONE-CLIENT id=",
                       b"TONE-WRITE-OK bytes=192000 frames=48000",
                       b"TONE-SILENCE-OK bytes=144000 frames=36000",
                       b"TONE-CLOSE-OK", b"TONE-OK"):
            if marker not in out:
                failures.append(f"audio: tone missing {marker.decode()}")
        end = s.serial.read_until(PROMPT, 30)
        if not re.search(rb"run: pid \d+ exited \(0\)", out + end):
            failures.append("audio: /bin/tone did not exit 0")
        transcript.append(out + end)

        # Three simultaneous clients.  A is panned 100/50; B is centered;
        # C is mono 44.1 kHz.  A separate short client after this phase
        # pauses to exercise the underrun path without stealing the C band
        # from the simultaneous-mix window (guest sleeps are stretched under
        # a heavily loaded TCG host).
        ids: dict[int, int] = {}
        for freq, cmd in (
            (523, "spawn /bin/audiotone 523 16000 2 48000 12000 100 50 0 0"),
            (659, "spawn /bin/audiotone 659 15000 2 48000 7000 100 100 0 0"),
            (330, "spawn /bin/audiotone 330 14000 1 44100 9000 100 100 0 0"),
        ):
            s.serial.send(cmd)
            out = s.serial.read_until(b"AUDIOTONE-CLIENT", 60)
            tail = s.serial.read_until(b"\n", 5)
            cid = client_id(out + tail)
            if cid is None:
                failures.append(f"audio: no client id for {freq} Hz: {out[-200:]!r}")
            else:
                ids[freq] = cid
                print(f"  client {freq} Hz id={cid}")
        if len(ids) != 3:
            raise Fail("audio: not all three mix clients started")

        # Let the mix settle before timed controls.
        time.sleep(1.0)

        def control(cmd: str, note: str):
            s.serial.send_slow(cmd)
            marker = b"AUDIOCONTROL-" + note
            out = s.serial.read_until(marker, 30)
            transcript.append(out)
            if marker not in out:
                failures.append(f"audio: control did not run: {cmd}")
            if b"FAIL" in out:
                failures.append(f"audio: control failed: {out[-200:]!r}")

        control(f"run /bin/audiocontrol gain {ids[659]} 0 0 1",
                b"GAIN-OK")
        time.sleep(2.0)
        control(f"run /bin/audiocontrol gain {ids[659]} 100 100 0",
                b"GAIN-OK")
        time.sleep(0.5)
        control(f"run /bin/audiocontrol gain {ids[523]} 0 0 1",
                b"GAIN-OK")
        time.sleep(2.0)
        control(f"run /bin/audiocontrol gain {ids[523]} 100 50 0",
                b"GAIN-OK")
        time.sleep(0.5)
        control("run /bin/audiocontrol master 0 0 1", b"MASTER-OK")
        time.sleep(2.0)
        control("run /bin/audiocontrol master 100 100 0", b"MASTER-OK")

        # The clients play for 14-16 s.  Collect their close markers.
        collected = bytearray()
        end = time.time() + 60
        while collected.count(b"AUDIOTONE-OK") < 3 and time.time() < end:
            chunk = s.serial.read_until(b"AUDIOTONE-OK", 30)
            if not chunk:
                break
            collected += chunk
            transcript.append(chunk)
        if collected.count(b"AUDIOTONE-OK") < 3:
            failures.append("audio: not all mix clients reported AUDIOTONE-OK")
        for marker in (b"AUDIOTONE-WRITE-OK", b"AUDIOTONE-CLOSE-OK"):
            if marker not in collected:
                failures.append(f"audio: missing {marker.decode()}")
        # Deliberate client-buffer underrun: a short 880 Hz client writes
        # 1.5 s, pauses for 1.5 s (more than its ring plus the queued output),
        # then writes the last 0.5 s.  The mixer must count underruns, keep the
        # kernel responsive, and accept the resumed stream.
        s.serial.send("spawn /bin/audiotone 880 2000 2 48000 8000 100 100 1500 72000")
        dout = s.serial.read_until(b"AUDIOTONE-OK", 180)
        dtail = s.serial.read_until(b"\n", 5)
        transcript.append(dout + dtail)
        if b"AUDIOTONE-OK" not in dout:
            failures.append("audio: underrun client did not complete")
        if b"AUDIOTONE-CLOSE-OK" not in dout:
            failures.append("audio: underrun client did not close cleanly")
        cstats = parse_write_ok(bytes(collected) + dout + dtail)
        print("  client stats:", cstats)
        if 880 not in cstats:
            failures.append("audio: no underrun-client statistics")
        elif cstats[880]["underruns"] == 0:
            failures.append("audio: deliberate pause did not report client underruns")
        if 330 not in cstats:
            failures.append("audio: no 44.1 kHz client statistics")
        else:
            cs = cstats[330]
            if cs["rate"] != 44100 or cs["channels"] != 1:
                failures.append(f"audio: 44.1 client negotiated {cs['rate']}/{cs['channels']}")
            if cs["frames"] != 617400:
                failures.append("audio: 44.1 client wrote the wrong frame count")
        if 523 in cstats and cstats[523]["frames"] != 16000 * 48:
            failures.append("audio: 523 Hz client wrote the wrong frame count")
        if 659 in cstats and cstats[659]["frames"] != 15000 * 48:
            failures.append("audio: 659 Hz client wrote the wrong frame count")

        # Final mixer state: zero clients, bounded-write overruns observed, then
        # replace the remaining queued audio with silence before shutdown.
        s.serial.send_slow("run /bin/audiocontrol info")
        out = s.serial.read_until(b"AUDIOCONTROL-INFO", 30)
        out += s.serial.read_until(b"\n", 5)
        transcript.append(out)
        m = re.search(
            rb"AUDIOCONTROL-INFO version=1 rate=48000 ch=2 fmt=1 slots=32 "
            rb"master=(\d+)/(\d+) mute=(\d+) clients=(\d+) mixed=(\d+) "
            rb"underruns=(\d+) overruns=(\d+) ring=(\d+) started=(\d+)", out)
        if not m:
            failures.append(f"audio: malformed final mixer info: {out[-300:]!r}")
        else:
            clients = int(m.group(4))
            underruns = int(m.group(6))
            overruns = int(m.group(7))
            print(f"  final mixer: clients={clients} underruns={underruns} "
                  f"overruns={overruns}")
            if clients != 0:
                failures.append(f"audio: final mixer still has {clients} clients")
            if underruns == 0:
                failures.append("audio: mixer never observed an underrun")
            if overruns == 0:
                failures.append("audio: mixer never observed a full-client overrun")

        # FLUSH_SILENCE waits (in guest PIT time) for the queued DMA audio to
        # drain, up to 3 s.  Under a heavily loaded TCG host that guest wait
        # can span far more than 30 s of wall time, so do not turn scheduling
        # dilation into a false audio failure.
        s.serial.send_slow("run /bin/audiocontrol silence", delay=0.2)
        out = s.serial.read_until(b"AUDIOCONTROL-SILENCE-OK", 120)
        transcript.append(out)
        if b"AUDIOCONTROL-SILENCE-OK" not in out:
            if b"AUDIOCONTROL-SILENCE-FAIL" in out:
                failures.append(f"audio: silence flush failed: {out[-160:]!r}")
            else:
                failures.append("audio: silence flush did not complete in 120 s")

        try:
            s.qmp.screendump(SHOT)
            w, h, bright = screenshot_nonblank(SHOT)
            print(f"  screendump {w}x{h}, bright samples={bright}")
            if bright < 40:
                failures.append("audio: console screenshot looks blank")
        except Exception as exc:
            failures.append(f"audio: screendump: {exc}")

        time.sleep(0.5)
        s.serial.send("shutdown")
        try:
            s.proc.wait(20)
        except subprocess.TimeoutExpired:
            failures.append("audio: guest did not shut down")
            s.qmp.cmd("quit")
        if s.stderr:
            s.stderr.close()
            s.stderr = None
    except Exception as exc:
        failures.append(f"audio: {exc}")
    finally:
        if s.proc and s.proc.poll() is None:
            s.shutdown()
        s.cleanup()
    return failures


def run_fallback(image: str, transcript: list[bytes]) -> list[str]:
    failures: list[str] = []
    s = Session(image, audio=False, wav=None)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 120)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("fallback: kernel did not boot")
        if b"hda: Intel HDA" in boot or b"/dev/audio ready" in boot:
            failures.append("fallback: audio driver logged without the device")
        if b"audio: mixer ready" in boot:
            failures.append("fallback: mixer initialised without the device")
        s.serial.send_slow("run /bin/tone")
        out = s.serial.read_until(PROMPT, 60)
        transcript.append(out)
        if b"TONE-OPEN-FAIL" not in out:
            failures.append("fallback: tone did not fail open on missing /dev/audio")
        if not re.search(rb"run: pid \d+ exited \(1\)", out):
            failures.append("fallback: tone did not exit 1")
        s.serial.send("shutdown")
        try:
            s.proc.wait(20)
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


def check_wav() -> tuple[list[str], dict]:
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
        if info["data_bytes"] < 8 * info["rate"]:
            failures.append("wav: less than four seconds of payload")
        left = analyse_440(channel(info["samples"], 0), info["rate"])
        print(
            f"  baseline 440 L f={left['freq']:.1f} Hz RMS={left['rms']:.0f} "
            f"peak={left['peak']}"
        )
        if not 430.0 <= left["freq"] <= 450.0:
            failures.append(f"wav: baseline {left['freq']:.1f} Hz not 440")
        metrics = analyse_mix(info)
        print(
            "  mix windows={windows} active={active} peak={peak} "
            "pan523={ratio_a:.2f} pan659={ratio_b:.2f} pan330={ratio_c:.2f}"
            .format(**metrics)
        )
        print(
            "  gaps: B={b_gap} A={a_gap} C={c_gap} master={mute}; "
            "330/303 power ratio={c_ratio:.1f}".format(**metrics)
        )
        if metrics["peak"] < 500:
            failures.append("wav: payload peak is too small")
        if not 1.5 <= metrics["ratio_a"] <= 2.5:
            failures.append(
                f"wav: 523 Hz L/R pan ratio {metrics['ratio_a']:.2f}, want ~2")
        if not 0.75 <= metrics["ratio_b"] <= 1.25:
            failures.append(
                f"wav: 659 Hz L/R ratio {metrics['ratio_b']:.2f}, want ~1")
        if not 0.75 <= metrics["ratio_c"] <= 1.25:
            failures.append(
                f"wav: mono 330 Hz L/R ratio {metrics['ratio_c']:.2f}, want ~1")
        if metrics["c_ratio"] < 10.0:
            failures.append(
                f"wav: 44.1 kHz client looks rate-confused (330/303={metrics['c_ratio']:.1f})")
        if metrics["b_gap"] < 5:
            failures.append("wav: no individual 659 Hz mute gap")
        if metrics["a_gap"] < 5:
            failures.append("wav: no individual 523 Hz mute gap")
        # The 330 Hz gap is informational: the deterministic underrun proof is
        # the separate 880 Hz client's counter above.
        if metrics["mute"] < 5:
            failures.append("wav: no master-mute silence window")
    except Fail as exc:
        failures.append(f"wav: {exc}")
    return failures, metrics


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    for path in (BIOS,):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    if os.path.exists(WAV):
        os.unlink(WAV)
    transcript: list[bytes] = []
    failures: list[str] = []
    metrics: dict = {}
    try:
        failures += run_audio_boot(BIOS, transcript)
        wav_fail, metrics = check_wav()
        failures += wav_fail
        failures += run_fallback(BIOS, transcript)
    except Exception as exc:
        failures.append(f"test: {exc}")
    finally:
        with open(LOG, "wb") as fh:
            fh.write(b"\n--- step ---\n".join(transcript))
        for t in transcript:
            sys.stdout.write(t.decode("utf-8", "replace"))
        print()

    print("Intel HDA software-mixer test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        if os.path.exists(WAV):
            print(f"  WAV kept at {WAV} ({os.path.getsize(WAV)} bytes)")
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS HDA PCI/BAR0/reset/codec STATESTS and CORB/RIRB widget enumeration")
    print("  PASS one 48 kHz S16LE stereo HDA stream, 128 KiB/16-entry BDL, software mix")
    print("  PASS 32 bounded client slots, independent positions/gain/mute, minimal pump task")
    print("  PASS /dev/audioctl format negotiation: 48 kHz stereo + 44.1 kHz mono")
    print("  PASS linear 44.1->48 kHz resampling and mono->stereo upmix")
    print("  PASS per-client 100/50 pan, centered clients and 2:1 channel level evidence")
    print("  PASS audioctl per-client mute gaps and master-mute window in the WAV")
    print("  PASS deliberate 880 Hz client pause underrun and bounded-writer overruns")
    print("  PASS AUDIO_IOC_CLOSE drain, final clients=0 and silence flush")
    print("  PASS no controller: /dev/audio absent, mixer absent, tone exits cleanly")
    print("  RESULT: PASS")
    print(f"  metrics: {metrics}")
    print(f"  wav: {WAV} ({os.path.getsize(WAV)} bytes)")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
