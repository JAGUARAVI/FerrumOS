#!/usr/bin/env python3
"""FerrumOS PulseAudio native-protocol + real libpulse end-to-end test.

Boots the BIOS image on q35 with an Intel HDA controller whose output is
captured by QEMU's WAV backend, starts the native `/bin/pulseaudio` server,
and runs a normal dynamically linked Linux program (`tests/pulse/pulse_probe.c`)
linked against the host's real `libpulse.so.0` / `libpulse-simple.so.0`
through the FerrumOS Linux ABI.

The QEMU WAV capture is the independent audio oracle:
  * 1 kHz at sink volume 100 and 440 Hz at volume 25 are both present at the
    correct frequency and the 25% tone is measurably quieter;
  * 660 Hz with the sink muted is silent;
  * an 880 Hz stream declared at 44.1 kHz is resampled to 880 Hz at 48 kHz,
    not the 958 Hz a missing resampler would produce;
  * a real `pa_simple_*` client's 523 Hz tone is present;
  * the server survives an abrupt client exit (stream reaped, next client OK).

Capture is a sink monitor source (`ferrum_hda.monitor`) backed by the kernel
`/dev/snd/pcmC0D0c` loopback:
  * real `parecord` records while real `paplay` plays 700/500/400 Hz tones and
    `pactl` changes the source volume to 25% and mutes it; the raw file is
    extracted from the guest FFS2 image and analysed on the host;
  * a real libpulse-simple client and the in-tree libpulse client record the
    same monitor while a native `/dev/audio` tone plays, and verify frequency
    and non-zero samples in-process;
  * `pactl list sources` and `pactl list source-outputs` enumerate the monitor
    and a live record stream (multiple simultaneous clients).

Negative checks: a wrong 256-byte cookie gets PA_ERR_ACCESS, an unknown sink
or source gets PA_ERR_NOENTITY, and unsupported record formats are refused.

Usage:
    tests/pulse/pulse_test.py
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
import wave

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
WAV = os.path.join(BUILD, "audio-pulse.wav")
WAV_UEFI = os.path.join(BUILD, "audio-pulse-uefi.wav")
UEFI_IMG = os.path.join(BUILD, "ferrum-uefi.img")
EFI_FAT = os.path.join(BUILD, "efi-fat.img")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"
LOG = os.path.join(BUILD, "audio-pulse-test.log")
LIVE_LOG = os.path.join(BUILD, "audio-pulse-serial.log")
PROMPT = b"ferrum:/# "

PROBE_SRC = os.path.join(ROOT, "tests", "pulse", "pulse_probe.c")
FERRUM_PROBE_SRC = os.path.join(ROOT, "tests", "pulse", "ferrum_pulse_probe.c")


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

    def send_slow(self, text: str, delay: float = 0.05):
        """Feed a command without overrunning the guest UART RX queue."""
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


class Session:
    def __init__(self, image: str, mode: str = "bios", wav: str = WAV):
        base = os.environ.get("TEST_TMPDIR") or "/tmp"
        self.dir = tempfile.mkdtemp(prefix="ferrum-pulse-", dir=base)
        self.serial_path = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.stderr_path = os.path.join(BUILD, "audio-pulse-qemu.stderr")
        self.image = image
        self.mode = mode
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
            "-audiodev", f"wav,id=snd0,path={self.wav}",
            "-device", "intel-hda",
            "-device", "hda-duplex,audiodev=snd0,use-timer=off",
        ]
        if self.mode == "uefi":
            vars_copy = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, vars_copy)
            cmd[1:1] = [
                "-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                "-drive", f"if=pflash,format=raw,file={vars_copy}",
            ]
        self.stderr = open(self.stderr_path, "wb")
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=self.stderr, env=env)
        self.live = open(LIVE_LOG, "ab")
        self.live.write(b"\n===== pulse serial =====\n")
        self.live.flush()
        self.serial = Serial(connect_unix(self.serial_path, 30), self.live)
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
                 "/usr/lib64", "/lib64", "/usr/lib"):
        for path in glob.glob(os.path.join(base, name_glob)):
            if os.path.isfile(path):
                return path
    return None


def build_probe() -> str:
    if shutil.which("gcc") is None:
        raise Fail("gcc not found; cannot build the libpulse probe")
    out = os.path.join(BUILD, "pulse-probe")
    subprocess.run(
        ["gcc", "-O2", "-o", out, PROBE_SRC, "-lpulse", "-lpulse-simple", "-lm"],
        check=True,
    )
    return out


def build_ferrum_client() -> tuple[str, str]:
    subprocess.run([os.path.join(ROOT, "user", "pulse-client", "build.sh")],
                   check=True, stdout=subprocess.DEVNULL)
    libdir = os.path.join(BUILD, "pulse-client")
    out = os.path.join(BUILD, "ferrum-pulse-probe")
    subprocess.run(
        ["gcc", "-O2", "-o", out, FERRUM_PROBE_SRC, "-L" + libdir,
         "-lpulse", "-lpulse-simple", "-lm",
         "-Wl,--disable-new-dtags,-rpath,/disk/lib/ferrum", "-lc"],
        check=True,
    )
    return out, libdir


def build_hostfs() -> str:
    exe = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if os.path.exists(exe):
        return exe
    env = dict(os.environ)
    env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
    subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                   check=True, env=env, stdout=subprocess.DEVNULL)
    return exe


def ldd_paths(binary: str) -> list[str]:
    out = subprocess.check_output(["ldd", binary], text=True)
    paths = []
    for line in out.splitlines():
        line = line.strip()
        if "=>" in line:
            p = line.split("=>", 1)[1].strip().split(" ")[0]
        elif line.startswith("/"):
            p = line.split(" ")[0]
        else:
            continue
        if p.startswith("/") and os.path.exists(p):
            paths.append(p)
    return paths


def stage_libs(hostfs: str, fs: str, probe: str, seen=None):
    seen = seen if seen is not None else set()
    for src in ldd_paths(probe):
        real = os.path.realpath(src)
        base = os.path.basename(src)
        if base in seen:
            continue
        seen.add(base)
        if base.startswith("ld-linux"):
            guest = "/lib64/" + base
        else:
            guest = "/lib/" + base
        subprocess.run([hostfs, "--image", fs, "--put", real, guest],
                       check=True, stdout=subprocess.DEVNULL)


def prepare_disk(work: str, uefi: bool = False) -> str:
    probe = build_probe()
    ferrum_probe, ferrum_libdir = build_ferrum_client()
    fs = os.path.join(work, "ffs2.img")
    shutil.copyfile(FS_BASE, fs)
    hostfs = build_hostfs()
    subprocess.run([hostfs, "--image", fs, "--put", probe, "/bin/pulse-probe"],
                   check=True, stdout=subprocess.DEVNULL)
    subprocess.run([hostfs, "--image", fs, "--put", ferrum_probe,
                    "/bin/ferrum-pulse-probe"],
                   check=True, stdout=subprocess.DEVNULL)
    for lib in ("libpulse.so.0", "libpulse-simple.so.0"):
        subprocess.run([hostfs, "--image", fs, "--put",
                        os.path.join(ferrum_libdir, lib), "/lib/ferrum/" + lib],
                       check=True, stdout=subprocess.DEVNULL)
    seen_libs = set()
    stage_libs(hostfs, fs, probe, seen_libs)
    wrapper_src = os.path.join(ROOT, "tests", "pulse", "pulse_cli_wrap.c")
    wrapper = os.path.join(BUILD, "pulse-cli")
    subprocess.run(["gcc", "-O2", "-static", "-o", wrapper, wrapper_src],
                   check=True, stdout=subprocess.DEVNULL)
    subprocess.run([hostfs, "--image", fs, "--put", wrapper, "/bin/pulse-cli"],
                   check=True, stdout=subprocess.DEVNULL)
    monitor_src = os.path.join(ROOT, "tests", "pulse", "pulse_monitor.c")
    monitor = os.path.join(BUILD, "pulse-monitor")
    subprocess.run(["gcc", "-O2", "-static", "-o", monitor, monitor_src],
                   check=True, stdout=subprocess.DEVNULL)
    subprocess.run([hostfs, "--image", fs, "--put", monitor, "/bin/pulse-monitor"],
                   check=True, stdout=subprocess.DEVNULL)
    pactl = shutil.which("pactl")
    pacat = shutil.which("pacat")
    parecord = shutil.which("parecord")
    if pactl:
        subprocess.run([hostfs, "--image", fs, "--put", os.path.realpath(pactl),
                        "/bin/pactl"], check=True, stdout=subprocess.DEVNULL)
        stage_libs(hostfs, fs, pactl, seen_libs)
    if pacat:
        subprocess.run([hostfs, "--image", fs, "--put", os.path.realpath(pacat),
                        "/bin/pacat"], check=True, stdout=subprocess.DEVNULL)
        subprocess.run([hostfs, "--image", fs, "--put", os.path.realpath(pacat),
                        "/bin/paplay"], check=True, stdout=subprocess.DEVNULL)
        stage_libs(hostfs, fs, pacat, seen_libs)
        wav = os.path.join(work, "pulse-tone.wav")
        with wave.open(wav, "wb") as w:
            w.setnchannels(2)
            w.setsampwidth(2)
            w.setframerate(48000)
            frames = bytearray()
            step = (700 << 32) // 48000
            phase = 0
            for _ in range(24000):
                v = int(12000 * math.sin(2 * math.pi * ((phase >> 32) % 48000) * 700 / 48000))
                phase = (phase + step) & ((1 << 64) - 1)
                frames += struct.pack("<hh", v, v)
            w.writeframes(bytes(frames))
        subprocess.run([hostfs, "--image", fs, "--put", wav,
                        "/audio/pulse-tone.wav"], check=True,
                       stdout=subprocess.DEVNULL)
    if parecord:
        subprocess.run([hostfs, "--image", fs, "--put",
                        os.path.realpath(parecord), "/bin/parecord"],
                       check=True, stdout=subprocess.DEVNULL)
        stage_libs(hostfs, fs, parecord, seen_libs)
    for freq in (700, 500, 400):
        wav = os.path.join(work, f"mon-{freq}.wav")
        with wave.open(wav, "wb") as w:
            w.setnchannels(2)
            w.setsampwidth(2)
            w.setframerate(48000)
            frames = bytearray()
            for i in range(43200):  # 900 ms
                v = int(12000 * math.sin(2 * math.pi * freq * i / 48000))
                frames += struct.pack("<hh", v, v)
            w.writeframes(bytes(frames))
        subprocess.run([hostfs, "--image", fs, "--put", wav,
                        f"/audio/mon-{freq}.wav"], check=True,
                       stdout=subprocess.DEVNULL)
    # Real libpulse reads $PULSE_COOKIE (set by the probe) or
    # ~/.config/pulse/cookie.  The server reads /disk/etc/pulse/cookie.
    good = bytes((i * 37 + 11) & 0xFF for i in range(256))
    bad = bytes((i * 91 + 7) & 0xFF for i in range(256))
    good_path = os.path.join(work, "cookie")
    bad_path = os.path.join(work, "bad-cookie")
    open(good_path, "wb").write(good)
    open(bad_path, "wb").write(bad)
    for host, guest in (
        (good_path, "/etc/pulse/cookie"),
        (good_path, "/etc/pulse-cookie"),
        (good_path, "/root/.config/pulse/cookie"),
        (bad_path, "/etc/pulse-bad-cookie"),
    ):
        subprocess.run([hostfs, "--image", fs, "--put", host, guest],
                       check=True, stdout=subprocess.DEVNULL)
    disk = os.path.join(work, "disk.img")
    cmd = [
        sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
        "--stage1", os.path.join(BUILD, "stage1.bin"),
        "--stage2", os.path.join(BUILD, "stage2.bin"),
        "--kernel", KERNEL, "--fs", fs, "--out", disk,
    ]
    if uefi:
        cmd[4:4] = ["--efi", EFI_FAT]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)
    return disk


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
    return {"path": path, "size": len(data), "channels": channels, "rate": rate,
            "bits": bits, "data_bytes": len(payload), "samples": samples}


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
    """Best target/wrong ratio in any window where the target is present.

    The tones are sequential and the 0.2 s analysis window can straddle two
    tones (for example 392/523 around the 440 segment).  Picking only the
    window with the largest target bin therefore measures leakage from a
    neighbour, not rate confusion.  The rate-confusion question is whether a
    clean window exists in which the target dominates the wrong bin, so take
    the maximum ratio among windows with a meaningful target component.
    """
    peak = max(w["e"][target] for w in windows)
    best = 0.0
    for w in windows:
        if w["e"][target] < peak * 0.02:
            continue
        r = math.sqrt(w["e"][target] / max(w["e"][wrong], 1e-9))
        if r > best:
            best = r
    return best


def analyse_wav(path: str = WAV) -> tuple[list[str], dict]:
    failures: list[str] = []
    metrics = {}
    try:
        if not os.path.exists(path):
            raise Fail(f"missing {path}")
        info = parse_wav(path)
        print(
            f"  WAV {info['path']} {info['size']} bytes, "
            f"{info['channels']}ch/{info['bits']}bit {info['rate']} Hz, "
            f"{info['data_bytes']} data bytes"
        )
        samples = info["samples"]
        rate = info["rate"]
        freqs = [1000.0, 440.0, 660.0, 880.0, 523.0, 392.0, 294.0, 700.0,
                 958.0, 919.0, 404.0]
        windows = window_bands(samples, rate, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(max(abs(v) for v in samples[::97]), 0)
        ratio = math.sqrt(peaks[1000.0] / max(peaks[440.0], 1e-9))
        mute = math.sqrt(peaks[660.0] / max(peaks[1000.0], 1e-9))
        simple = math.sqrt(peaks[523.0] / max(peaks[1000.0], 1e-9))
        wrong1000 = same_window_ratio(windows, 1000.0, 919.0)
        wrong440 = same_window_ratio(windows, 440.0, 404.0)
        wrong880 = same_window_ratio(windows, 880.0, 958.0)
        metrics = {
            "peak": peak, "p1000": peaks[1000.0], "p440": peaks[440.0],
            "p660": peaks[660.0], "p880": peaks[880.0], "p523": peaks[523.0],
            "p392": peaks[392.0], "p294": peaks[294.0], "p700": peaks[700.0],
            "volume_ratio": ratio, "mute_ratio": mute, "simple_ratio": simple,
            "wrong1000": wrong1000, "wrong440": wrong440, "wrong880": wrong880,
        }
        print(
            "  bands: 1k={:.0f} 440={:.0f} 660={:.0f} 880={:.0f} 523={:.0f}; "
            "peak={} volume_ratio={:.2f} mute_ratio={:.3f} simple_ratio={:.2f}".format(
                peaks[1000.0], peaks[440.0], peaks[660.0], peaks[880.0],
                peaks[523.0], peak, ratio, mute, simple))
        print("  rate-confusion ratios: 1k/919={:.1f} 440/404={:.1f} 880/958={:.1f}".format(
            wrong1000, wrong440, wrong880))
        if peak < 500:
            failures.append("wav: payload peak is too small")
        if peaks[1000.0] <= 0 or peaks[440.0] <= 0:
            failures.append("wav: missing 1 kHz or 440 Hz PulseAudio tone")
        if ratio < 2.0:
            failures.append(f"wav: volume 25 tone is only {ratio:.2f}x quieter than 100")
        if mute > 0.10:
            failures.append(f"wav: muted 660 Hz tone is audible (ratio {mute:.3f})")
        if simple < 0.05:
            failures.append(f"wav: pa_simple 523 Hz tone is missing (ratio {simple:.3f})")
        if peaks[392.0] <= 0:
            failures.append("wav: in-tree libpulse 392 Hz async tone is missing")
        if peaks[294.0] <= 0:
            failures.append("wav: in-tree libpulse 294 Hz pa_simple tone is missing")
        if peaks[700.0] <= 0:
            failures.append("wav: real paplay 700 Hz tone is missing")
        if peaks[880.0] <= 0:
            failures.append("wav: 44.1 kHz 880 Hz resampled tone is missing")
        if wrong1000 < 8.0:
            failures.append(f"wav: 1 kHz tone looks rate-confused ({wrong1000:.1f})")
        if wrong440 < 8.0:
            failures.append(f"wav: 440 Hz tone looks rate-confused ({wrong440:.1f})")
        if wrong880 < 8.0:
            failures.append(f"wav: 44.1 kHz tone was not resampled ({wrong880:.1f})")
    except Fail as exc:
        failures.append(f"wav: {exc}")
    return failures, metrics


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


def analyse_monitor_raw(path: str) -> tuple[list[str], dict]:
    """Verify real parecord captured 700 Hz (100%), 500 Hz (25%) and silence
    for the muted 400 Hz phase.  The raw file comes from the guest FFS2 image,
    so this is not the server's own in-process view of the samples."""
    failures: list[str] = []
    metrics: dict = {}
    try:
        if not os.path.exists(path):
            raise Fail(f"missing extracted parecord raw file {path}")
        data = open(path, "rb").read()
        if len(data) < 48000:
            raise Fail(f"{path}: only {len(data)} bytes")
        if len(data) % 4:
            failures.append(f"monitor: raw size {len(data)} is not stereo S16 frames")
        samples = array.array("h")
        samples.frombytes(data[: len(data) & ~3])
        if sys.byteorder != "little":
            samples.byteswap()
        freqs = [700.0, 500.0, 400.0, 523.0, 919.0]
        windows = window_bands(samples, 48000, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(abs(v) for v in samples[::97])
        mean = sum(abs(v) for v in samples[::97]) / max(len(samples[::97]), 1)
        amp_500 = math.sqrt(peaks[500.0] / max(peaks[700.0], 1e-9))
        mute_400 = math.sqrt(peaks[400.0] / max(peaks[700.0], 1e-9))
        metrics = {
            "path": path,
            "bytes": len(data),
            "frames": len(samples) // 2,
            "peak": peak,
            "mean": mean,
            "p700": peaks[700.0],
            "p500": peaks[500.0],
            "p400": peaks[400.0],
            "amp_500": amp_500,
            "mute_400": mute_400,
        }
        print(
            f"  monitor {path}: {len(data)} bytes, {len(samples)//2} frames, "
            f"peak={peak} mean={mean:.1f} p700={peaks[700.0]:.0f} "
            f"p500={peaks[500.0]:.0f} p400={peaks[400.0]:.0f} "
            f"amp500={amp_500:.2f} mute400={mute_400:.3f}"
        )
        if peak < 500:
            failures.append("monitor: captured peak is too small (zero/fake input?)")
        if mean < 50:
            failures.append(f"monitor: mean |sample| {mean:.1f} is too small")
        if peaks[700.0] <= 0:
            failures.append("monitor: 700 Hz tone is missing")
        if peaks[500.0] <= 0:
            failures.append("monitor: 500 Hz tone is missing")
        if not (0.08 <= amp_500 <= 0.60):
            failures.append(
                f"monitor: source volume 25% produced amplitude ratio {amp_500:.2f}")
        if mute_400 > 0.10:
            failures.append(
                f"monitor: muted 400 Hz phase is audible (ratio {mute_400:.3f})")
    except Fail as exc:
        failures.append(f"monitor: {exc}")
    return failures, metrics


def run_boot(disk: str, transcript: list[bytes], mode: str = "bios",
             wav: str = WAV, full: bool = True) -> list[str]:
    failures: list[str] = []
    s = Session(disk, mode=mode, wav=wav)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            failures.append("pulse: kernel did not boot")
        for marker in (b"hda: Intel HDA", b"hda: /dev/audio ready",
                       b"alsa: /dev/snd/controlC0 + pcmC0D0p + pcmC0D0c + timer ready",
                       b"pcmC0D0c is a sink-monitor loopback"):
            if marker not in boot:
                failures.append(f"pulse: boot log missing {marker.decode()}")

        def run_child(cmd: str, timeout: float = 180.0) -> bytes:
            """Run a foreground linux/linux-dyn child and wait for its exit
            line before consuming the prompt.  The shell can print the prompt
            before the child's final line, so waiting only for the prompt
            races the child's stdout."""
            s.serial.send(cmd)
            out = s.serial.read_until(b"exited (", timeout)
            out += s.serial.read_until(b")\n", 10)
            out += s.serial.read_until(PROMPT, 10)
            transcript.append(out)
            return out

        def run(cmd: str, marker: bytes, timeout: float = 180.0,
                slow: bool = False) -> bytes:
            if slow:
                s.serial.send_slow(cmd)
            else:
                s.serial.send(cmd)
            out = s.serial.read_until(marker, timeout)
            out += s.serial.read_until(b"exited (", 30)
            out += s.serial.read_until(b")\n", 5)
            out += s.serial.read_until(PROMPT, 10)
            transcript.append(out)
            return out

        def run_prompt(cmd: str, timeout: float = 180.0) -> bytes:
            return run_child(cmd, timeout)

        s.serial.send("spawn /bin/pulseaudio --socket /tmp/pulse/native "
                      "--cookie /disk/etc/pulse/cookie")
        ready = s.serial.read_until(b"PULSE-SERVER-READY", 60)
        tail = s.serial.read_until(PROMPT, 10)
        transcript.append(ready + tail)
        if b"PULSE-SERVER-READY" not in ready + tail:
            failures.append("pulse: server did not become ready")
            return failures
        m = re.search(rb"spawn: pid (\d+)", ready + tail)
        server_pid = m.group(1).decode() if m else None
        if b"version=20" not in ready + tail:
            failures.append("pulse: server did not negotiate protocol v20")
        if b"capture=monitor" not in ready + tail:
            failures.append("pulse: server did not advertise monitor capture")

        out = run("linux-dyn /disk/bin/pulse-probe info", b"PULSE-INFO-OK")
        for marker in (b"PULSE-INFO-PACKAGE=FerrumOS PulseAudio",
                       b"PULSE-INFO-SINK index=0 name=ferrum_hda",
                       b"PULSE-INFO-SOURCE index=0 name=ferrum_hda.monitor monitor_of_sink=0",
                       b"DEFAULT-SOURCE=ferrum_hda.monitor",
                       b"PULSE-INFO-OK sinks=1 sources=1"):
            if marker not in out:
                failures.append(f"pulse: info missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("pulse: info probe did not exit 0")

        if not full:
            out = run("linux-dyn /disk/bin/pulse-probe play 1000 1200 100 0",
                      b"PULSE-PLAY-OK")
            if b"PULSE-PLAY-OK frames=57600" not in out:
                failures.append("pulse-uefi: 1 kHz play failed")
            out = run("linux-dyn /disk/bin/pulse-probe exit-daemon",
                      b"PULSE-EXIT-DAEMON-OK")
            if b"PULSE-EXIT-DAEMON-OK" not in out:
                failures.append("pulse-uefi: exit-daemon failed")
            time.sleep(0.5)
            s.serial.send("shutdown")
            try:
                s.proc.wait(30)
            except subprocess.TimeoutExpired:
                failures.append("pulse-uefi: guest did not shut down")
                s.qmp.cmd("quit")
            return failures

        # Real command-line clients from pulseaudio-utils, through the Linux
        # ABI against the same server.  pulse-cli sets PULSE_COOKIE/SERVER.
        out = run_prompt("linux /disk/bin/pulse-cli /disk/bin/pactl info")
        if b"Server Name: FerrumOS PulseAudio" not in out:
            failures.append("pulse: real pactl info did not see the server")
        if b"Default Sink: ferrum_hda" not in out:
            failures.append("pulse: real pactl info did not see the sink")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out):
            failures.append("pulse: real pactl info did not exit 0")
        out = run_prompt("linux /disk/bin/pulse-cli /disk/bin/pactl "
                         "list sinks short")
        if b"ferrum_hda" not in out:
            failures.append("pulse: real pactl list sinks did not see ferrum_hda")
        out = run_prompt("linux /disk/bin/pulse-cli /disk/bin/pactl "
                         "list sources short")
        if b"ferrum_hda.monitor" not in out:
            failures.append("pulse: real pactl list sources did not see the monitor")
        # GET_CLIENT_INFO_LIST: the reply's proplist values must not keep the
        # trailing NUL that libpulse puts in the wire length, or the client's
        # tag parser desynchronises after the first string and reports
        # PA_ERR_PROTOCOL.  This is the regression that the real audio gate
        # (cubeb connects and enumerates clients) also depends on.
        out = run_prompt("linux /disk/bin/pulse-cli /disk/bin/pactl "
                         "list short clients")
        if b"pactl" not in out or b"Protocol error" in out:
            failures.append("pulse: real pactl list short clients failed "
                            "(GET_CLIENT_INFO_LIST proplist framing)")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out):
            failures.append("pulse: real pactl list short clients did not "
                            "exit 0")
        out = run_prompt("linux /disk/bin/pulse-cli /disk/bin/paplay "
                         "/disk/audio/pulse-tone.wav")
        if not re.search(rb"linux: pid \d+ exited \(0\)", out):
            failures.append("pulse: real paplay WAV playback did not exit 0")

        out = run("linux-dyn /disk/bin/pulse-probe play 1000 1200 100 0",
                  b"PULSE-PLAY-OK")
        for marker in (b"PULSE-PLAY-START hz=1000", b"PULSE-PLAY-WRITTEN",
                       b"PULSE-PLAY-LATENCY", b"PULSE-PLAY-DRAIN",
                       b"PULSE-PLAY-OK frames=57600"):
            if marker not in out:
                failures.append(f"pulse: 1 kHz play missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("pulse: 1 kHz play did not exit 0")

        out = run("linux-dyn /disk/bin/pulse-probe play 440 1200 25 0",
                  b"PULSE-PLAY-OK")
        if b"PULSE-PLAY-OK frames=57600" not in out:
            failures.append("pulse: 440 Hz volume play failed")

        out = run("linux-dyn /disk/bin/pulse-probe play 660 800 100 1",
                  b"PULSE-PLAY-OK")
        if b"PULSE-PLAY-OK frames=38400" not in out:
            failures.append("pulse: muted play failed")

        out = run("linux-dyn /disk/bin/pulse-probe play 880 1000 100 0 44100 3",
                  b"PULSE-PLAY-OK")
        for marker in (b"PULSE-PLAY-START hz=880", b"rate=44100",
                       b"PULSE-PLAY-OK frames=44100"):
            if marker not in out:
                failures.append(f"pulse: 44.1 kHz play missing {marker.decode()}")

        out = run("linux-dyn /disk/bin/pulse-probe simple 523 800 100 0",
                  b"PULSE-SIMPLE-OK")
        if b"PULSE-SIMPLE-OK frames=38400" not in out:
            failures.append("pulse: pa_simple play failed")

        out = run("linux-dyn /disk/bin/ferrum-pulse-probe", b"FERRUM-PULSE-OK")
        for marker in (b"FERRUM-PULSE-INFO name=FerrumOS PulseAudio",
                       b"FERRUM-PULSE-SINK index=0 name=ferrum_hda",
                       b"FERRUM-PULSE-SOURCE index=0 name=ferrum_hda.monitor",
                       b"FERRUM-PULSE-ASYNC-OK frames=28800",
                       b"FERRUM-PULSE-SIMPLE-OK frames=14400",
                       b"FERRUM-PULSE-OK info=1 sink=1 source=1"):
            if marker not in out:
                failures.append(f"pulse: in-tree libpulse missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("pulse: in-tree libpulse probe did not exit 0")

        out = run("linux-dyn /disk/bin/pulse-probe bad-auth", b"PULSE-BAD-AUTH-DONE")
        if b"PULSE-CONNECT-FAIL err=1" not in out:
            failures.append("pulse: wrong cookie did not get PA_ERR_ACCESS")
        if b"PULSE-BAD-AUTH-UNEXPECTED-OK" in out:
            failures.append("pulse: wrong cookie was accepted")

        out = run("linux-dyn /disk/bin/pulse-probe unknown-sink",
                  b"PULSE-UNKNOWN-SINK")
        if b"err=5" not in out:
            failures.append("pulse: unknown sink did not get PA_ERR_NOENTITY")

        # Real libpulse-simple records the monitor while a native mixer tone
        # plays.  This is the independent sample/frequency proof for capture;
        # the 700 Hz power must dominate a 900 Hz control bin.
        def spawn_tone(ms: int) -> str | None:
            s.serial.send(f"spawn /bin/audiotone 700 {ms} 2 48000 12000 100 100 0 0")
            out = s.serial.read_until(b"AUDIOTONE-CLIENT", 60)
            out += s.serial.read_until(b"\n", 5)
            transcript.append(out)
            if b"AUDIOTONE-CLIENT" not in out:
                failures.append("pulse: record tone client did not start")
                return None
            m = re.search(rb"spawn: pid (\d+)", out)
            return m.group(1).decode() if m else None

        def mixer_clients() -> int | None:
            out = run("run /bin/audiocontrol info", b"AUDIOCONTROL-INFO", 60,
                      slow=True)
            m = re.search(rb"clients=(\d+)", out)
            return int(m.group(1)) if m else None

        def stop_tone(pid: str | None):
            if not pid:
                return
            s.serial.send_slow(f"kill {pid}")
            out = s.serial.read_until(PROMPT, 30)
            transcript.append(out)
            # kill(2) only queues the signal: the native client keeps its
            # exclusive mixer slot until it is scheduled and tears down.  The
            # Pulse server must open pcmC0D0p for the next paplay, so wait for
            # the slot to disappear instead of racing it (a busy device used
            # to surface as a generic ENOMEM through the native open path).
            deadline = time.time() + 30
            while time.time() < deadline:
                n = mixer_clients()
                if n == 0:
                    return
                time.sleep(0.25)
            failures.append(
                "pulse: killed native tone client did not release the mixer")

        pid = spawn_tone(60000)
        out = run("linux-dyn /disk/bin/pulse-probe record 700 1200",
                  b"PULSE-RECORD-OK", 180)
        for marker in (b"PULSE-RECORD-STATS", b"PULSE-RECORD-OK frames=57600 hz=700"):
            if marker not in out:
                failures.append(f"pulse: real libpulse record missing {marker.decode()}")
        if not re.search(rb"linux-dyn: pid \d+ exited \(0\)", out):
            failures.append("pulse: real libpulse record did not exit 0")
        stop_tone(pid)

        # A fresh tone covers the second (in-tree libpulse) Linux-ABI startup.
        pid = spawn_tone(60000)
        out = run("linux-dyn /disk/bin/ferrum-pulse-probe record 700 1200",
                  b"FERRUM-PULSE-RECORD-OK", 180)
        for marker in (b"FERRUM-PULSE-RECORD-STATS",
                       b"FERRUM-PULSE-RECORD-OK frames=57600 hz=700"):
            if marker not in out:
                failures.append(f"pulse: in-tree record missing {marker.decode()}")
        stop_tone(pid)

        # Real parecord + paplay + pactl monitor loop.  The raw recording is
        # extracted from the guest FFS2 image after shutdown and analysed on
        # the host (700 Hz at 100%, 500 Hz at 25%, 400 Hz muted).
        out = run_prompt("linux /disk/bin/pulse-monitor "
                         "/disk/pulse-monitor.raw /disk/audio/mon-700.wav "
                         "/disk/audio/mon-500.wav /disk/audio/mon-400.wav", 300)
        for marker in (b"MONITOR-START", b"MONITOR-RECORD-READY",
                       b"MONITOR-PHASE-1", b"MONITOR-CHILD-OK paplay-1",
                       b"MONITOR-PHASE-SOURCE-OUTPUTS", b"MONITOR-CHILD-OK pactl-source-outputs",
                       b"MONITOR-PHASE-2", b"MONITOR-CHILD-OK pactl-volume-25",
                       b"MONITOR-PHASE-3", b"MONITOR-CHILD-OK pactl-mute", b"MONITOR-OK"):
            if marker not in out:
                failures.append(f"pulse: monitor loop missing {marker.decode()}")
        if b"MONITOR-FAIL" in out:
            failures.append("pulse: monitor loop reported a child failure")
        if b"ferrum_hda.monitor" not in out:
            failures.append("pulse: pactl list source-outputs did not name the monitor")
        if b"pulse-monitor-rec" not in out:
            failures.append("pulse: pactl list source-outputs did not name parecord client")

        # Native playback exclusivity: while a /dev/audio mixer client owns
        # the sink, the server's pcmC0D0p open must fail EBUSY.  The native
        # open path must surface that errno (-16), not the old generic ENOMEM
        # (-2) that hid the real cause of a failed paplay stream.
        pid = spawn_tone(60000)
        out = run("linux /disk/bin/pulse-cli /disk/bin/paplay "
                  "/disk/audio/mon-700.wav", b"Stream error", 180)
        if b"PULSE-ALSA-OPEN-FAIL ret=-16" not in out:
            failures.append("pulse: busy playback did not report EBUSY (-16)")
        stop_tone(pid)

        out = run("linux-dyn /disk/bin/pulse-probe abrupt", b"PULSE-ABRUPT-OK")
        if b"PULSE-ABRUPT-OK" not in out:
            failures.append("pulse: abrupt client did not start")
        # The server must notice EOF, delete the stream and stay alive.  The
        # run() helper may already have consumed the server's close line while
        # waiting for the shell prompt, so accept either copy.
        reaped = out
        if b"PULSE-CLIENT-CLOSE" not in reaped:
            reaped += s.serial.read_until(b"PULSE-CLIENT-CLOSE", 30)
            transcript.append(reaped)
        if b"PULSE-CLIENT-CLOSE" not in reaped:
            failures.append("pulse: server did not reap the abrupt client")
        out = run("linux-dyn /disk/bin/pulse-probe info", b"PULSE-INFO-OK")
        if b"PULSE-INFO-OK sinks=1 sources=1" not in out:
            failures.append("pulse: server did not survive the abrupt client")

        out = run("linux-dyn /disk/bin/pulse-probe exit-daemon",
                  b"PULSE-EXIT-DAEMON-OK")
        if b"PULSE-EXIT-DAEMON-OK" not in out:
            failures.append("pulse: PA_COMMAND_EXIT was not accepted")
        # The daemon prints its exit marker after the client reply; the shell
        # prompt may have been consumed already.
        out2 = s.serial.read_until(b"PULSE-SERVER-EXIT", 30)
        transcript.append(out2)
        if b"PULSE-SERVER-EXIT" not in out + out2:
            failures.append("pulse: server did not exit cleanly")
        time.sleep(0.5)
        s.serial.send("shutdown")
        try:
            s.proc.wait(30)
        except subprocess.TimeoutExpired:
            failures.append("pulse: guest did not shut down")
            s.qmp.cmd("quit")
    except Exception as exc:
        failures.append(f"pulse: {exc}")
    finally:
        if s.proc and s.proc.poll() is None:
            s.shutdown()
        s.cleanup()
    return failures


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()
    for path in (BIOS, FS_BASE, KERNEL):
        if not os.path.exists(path):
            print(f"missing {path}; run make all")
            return 2
    for p in (WAV, WAV_UEFI):
        if os.path.exists(p):
            os.unlink(p)
    with open(LIVE_LOG, "wb"):
        pass
    base = os.environ.get("TEST_TMPDIR") or "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-pulse-work-", dir=base)
    transcript: list[bytes] = []
    failures: list[str] = []
    metrics: dict = {}
    try:
        disk = prepare_disk(work)
        failures += run_boot(disk, transcript)
        wav_fail, metrics = analyse_wav()
        failures += wav_fail
        fs_img = extract_ffs2(disk, os.path.join(work, "guest-fs.img"))
        raw = os.path.join(work, "pulse-monitor.raw")
        subprocess.run([build_hostfs(), "--image", fs_img, "--get",
                        "/pulse-monitor.raw", raw], check=True,
                       stdout=subprocess.DEVNULL)
        mon_fail, mon_metrics = analyse_monitor_raw(raw)
        failures += mon_fail
        metrics["monitor"] = mon_metrics
        if (os.path.exists(EFI_FAT) and os.path.exists(OVMF_CODE) and
                os.path.exists(OVMF_VARS)):
            udisk = prepare_disk(work, uefi=True)
            failures += run_boot(udisk, transcript, mode="uefi",
                                 wav=WAV_UEFI, full=False)
            try:
                uinfo = parse_wav(WAV_UEFI)
                ufreqs = [1000.0, 919.0]
                uw = window_bands(uinfo["samples"], uinfo["rate"], ufreqs)
                up = band_peaks(uw, ufreqs)
                if up[1000.0] <= 0 or up[1000.0] < up[919.0] * 8:
                    failures.append("pulse-uefi: 1 kHz WAV tone is missing or rate-confused")
                else:
                    print("  UEFI WAV 1 kHz tone present")
            except Fail as exc:
                failures.append(f"pulse-uefi: {exc}")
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

    print("FerrumOS PulseAudio native protocol + real libpulse test")
    if failures:
        for f in failures:
            print("  FAIL", f)
        if os.path.exists(WAV):
            print(f"  WAV kept at {WAV} ({os.path.getsize(WAV)} bytes)")
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS native /bin/pulseaudio server over AF_UNIX, protocol v20")
    print("  PASS real libpulse.so.0 context/server/sink/source introspection")
    print("  PASS async pa_stream playback, REQUEST credits, latency and drain")
    print("  PASS real libpulse-simple.so.0 pa_simple_* playback")
    print("  PASS real pactl info/list and paplay WAV through the Linux ABI")
    print("  PASS in-tree libpulse.so.0/libpulse-simple.so.0 protocol client")
    print("  PASS sink volume/mute reaches the HDA codec (QEMU WAV capture)")
    print("  PASS 44.1 kHz stream resampled to 48 kHz (880 Hz, not 958 Hz)")
    print("  PASS wrong cookie -> PA_ERR_ACCESS, unknown sink -> PA_ERR_NOENTITY")
    print("  PASS source enumeration: ferrum_hda.monitor is the sink monitor")
    print("  PASS real parecord + paplay + pactl monitor loop, raw capture analysed")
    print("  PASS source volume 25% and mute affect recorded samples")
    print("  PASS real libpulse and in-tree libpulse monitor recording (700 Hz)")
    print("  PASS multiple simultaneous clients (parecord, paplay, pactl)")
    print("  PASS busy playback -> EBUSY (-16), next stream still works")
    print("  PASS abrupt client EOF reaped, server remains healthy")
    if os.path.exists(WAV_UEFI):
        print("  PASS UEFI boot: server + real libpulse 1 kHz playback (WAV)")
    print("  RESULT: PASS")
    print(f"  metrics: {metrics}")
    print(f"  wav: {WAV} ({os.path.getsize(WAV)} bytes)")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
