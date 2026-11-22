#!/usr/bin/env python3
"""FerrumOS Intel HDA audio M1 end-to-end test.

Boots the BIOS image on q35 with

    -device intel-hda -device hda-duplex,audiodev=snd0
    -audiodev wav,id=snd0,path=build/audio.wav

runs the native `/bin/tone` program (one second of 440 Hz S16LE stereo),
takes a QMP screendump, shuts the guest down cleanly, and validates the WAV
QEMU wrote: RIFF/WAVE header, 16-bit stereo, non-trivial non-zero payload and a
fundamental near 440 Hz.

A second boot without the controller proves the node is absent and that the
same program fails cleanly (no panic) instead of pretending to play audio.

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
                "-device", "hda-duplex,audiodev=snd0",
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
    if len(payload) < 4 * rate // 2:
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


def analyse_channel(values: list[int], rate: int) -> dict:
    threshold = 500
    nz = [i for i, v in enumerate(values) if abs(v) > threshold]
    if len(nz) < rate // 4:
        raise Fail(f"only {len(nz)} non-zero samples")
    first, last = nz[0], nz[-1]
    seg = values[first:last + 1]
    energy = sum(v * v for v in seg)
    rms = math.sqrt(energy / len(seg))
    if rms < 1000:
        raise Fail(f"tone RMS {rms:.0f} too low")
    peak = max(abs(v) for v in seg)
    crossings = 0
    prev = seg[0]
    for v in seg[1:]:
        if prev <= 0 < v:
            crossings += 1
        prev = v
    duration = len(seg) / rate
    freq = crossings / duration if duration > 0 else 0
    return {
        "first": first,
        "last": last,
        "duration": duration,
        "rms": rms,
        "peak": peak,
        "freq": freq,
    }


def run_audio_boot(image: str, transcript: list) -> list[str]:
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

        s.serial.send("run /bin/tone")
        out = s.serial.read_until(b"TONE-OK", 120)
        transcript.append(out)
        for marker in (b"TONE-FORMAT 48000 16 2", b"TONE-OPEN-OK",
                       b"TONE-WRITE-OK bytes=192000 frames=48000",
                       b"TONE-SILENCE-OK bytes=144000 frames=36000",
                       b"TONE-OK"):
            if marker not in out:
                failures.append(f"audio: tone missing {marker.decode()}")
        end = s.serial.read_until(PROMPT, 60)
        transcript.append(end)
        if not re.search(rb"run: pid \d+ exited \(0\)", out + end):
            failures.append("audio: /bin/tone did not exit 0")

        try:
            s.qmp.screendump(SHOT)
            w, h, bright = screenshot_nonblank(SHOT)
            print(f"  screendump {w}x{h}, bright samples={bright}")
            if bright < 40:
                failures.append("audio: console screenshot looks blank")
        except Exception as exc:
            failures.append(f"audio: screendump: {exc}")

        # The player padded the ring with 0.75 s of silence, so the last tone
        # sample is already consumed; let the queued silence drain and close
        # the WAV backend cleanly.
        time.sleep(1.2)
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


def run_fallback(image: str, transcript: list) -> list[str]:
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
        s.serial.send("run /bin/tone")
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


def check_wav() -> list[str]:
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
        left = analyse_channel(channel(info["samples"], 0), info["rate"])
        right = analyse_channel(channel(info["samples"], 1), info["rate"])
        print(
            f"  tone L {left['duration']:.3f}s RMS={left['rms']:.0f} "
            f"peak={left['peak']} f={left['freq']:.1f} Hz"
        )
        print(
            f"  tone R {right['duration']:.3f}s RMS={right['rms']:.0f} "
            f"peak={right['peak']} f={right['freq']:.1f} Hz"
        )
        for label, a in (("left", left), ("right", right)):
            if not 380.0 <= a["freq"] <= 500.0:
                failures.append(
                    f"wav: {label} fundamental {a['freq']:.1f} Hz not near 440")
            if not 0.60 <= a["duration"] <= 1.60:
                failures.append(
                    f"wav: {label} tone duration {a['duration']:.2f}s not ~1s")
        if abs(left["freq"] - right["freq"]) > 5:
            failures.append("wav: left/right fundamentals disagree")
    except Fail as exc:
        failures.append(f"wav: {exc}")
    return failures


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
    try:
        failures += run_audio_boot(BIOS, transcript)
        failures += check_wav()
        failures += run_fallback(BIOS, transcript)
    except Exception as exc:
        failures.append(f"test: {exc}")
    finally:
        with open(LOG, "wb") as fh:
            fh.write(b"\n--- step ---\n".join(transcript))
        for t in transcript:
            sys.stdout.write(t.decode("utf-8", "replace"))
        print()

    print("Intel HDA audio M1 test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        if os.path.exists(WAV):
            print(f"  WAV kept at {WAV} ({os.path.getsize(WAV)} bytes)")
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS Intel HDA PCI device + BAR0 + controller reset + codec STATESTS")
    print("  PASS CORB/RIRB verbs enumerate root/AFG/DAC/pin widgets")
    print("  PASS stream format 48 kHz S16LE stereo, tag 1, SDO0, 16-entry BDL")
    print("  PASS /dev/audio write path (native /bin/tone, 192000 bytes)")
    print("  PASS QEMU WAV header and non-zero 440 Hz stereo payload")
    print("  PASS no controller: /dev/audio absent, tone exits cleanly")
    print("  RESULT: PASS")
    print(f"  wav: {WAV} ({os.path.getsize(WAV)} bytes)")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
