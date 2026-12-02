#!/usr/bin/env python3
"""FerrumOS unprivileged desktop-audio session gate.

Boots the DM image, logs in as the fixture account `ferrum` through the real
libpam stack (`pam_unix`) and logind, and runs `/bin/audiosession` as uid 1000
inside that session.  No step of the audio proof runs as root:

  * audiosession stats every devtmpfs audio node and asserts the root-owned
    0666 policy, then opens each node as uid 1000;
  * it holds `/dev/snd/pcmC0D0p` and `/dev/snd/pcmC0D0c` and proves an honest
    second-open EBUSY (and reports that `/dev/audio` is a shared mixer);
  * it starts the native `/bin/pulseaudio` server and plays 1000 Hz (vol 100),
    440 Hz (vol 25), 660 Hz (muted) and 523 Hz (`pa_simple`) through a real
    dynamically linked libpulse client;
  * after the server exits it plays 880 Hz (vol 100), 392 Hz (vol 25) and
    294 Hz (muted) through real libasound on `/dev/snd/pcmC0D0p`;
  * `loginctl list-sessions` must show the live uid-1000 session while the
    tone sequence runs.

QEMU's WAV audiodev output is the independent oracle.  The host analysis
checks frequency, relative volume, mute silence and a plausible peak for
every tone, exactly like tests/pulse/pulse_test.py and
tests/audio/alsa_test.py.

Capture is a sink monitor (`pcmC0D0c` backed by the played HDA frames), not an
ADC or microphone; there is no physical-hardware claim.

Usage:
    tests/audio/session_test.py [--keep] [--capture DIR]
"""

from __future__ import annotations

import argparse
import array
import json
import math
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
sys.path.insert(0, os.path.join(ROOT, "tests", "pulse"))
sys.path.insert(0, os.path.join(ROOT, "tests", "audio"))

# Use the bounded QEMU launcher (one guest on this host, larger TCG cache).
os.environ["PATH"] = os.path.join(ROOT, "tools", "qemu-slots") + os.pathsep + os.environ.get("PATH", "")
os.environ.setdefault("QEMU_SLOTS", "1")

import wayland_test as w  # noqa: E402
from dm_image import build_disk  # noqa: E402
import pulse_test as pulse  # noqa: E402
import alsa_test as alsa  # noqa: E402

BUILD = os.path.join(ROOT, "build")
BIOS = os.path.join(BUILD, "ferrum-bios.img")
PAM = os.path.join(BUILD, "pam")
DISKBIN = os.path.join(BUILD, "diskbin")
WAV = os.path.join(BUILD, "audio-session.wav")
LOG = os.path.join(BUILD, "audio-session-test.log")
DEFAULT_EVIDENCE = os.path.join(ROOT, "tests", "audio", "evidence-2026-12-02-session")


def fail(msg: str) -> None:
    raise w.Fail(msg)


def expect(s, marker: bytes, start: int = 0, timeout: float = 900) -> bytes:
    end = time.time() + timeout
    while time.time() < end:
        data = bytes(s.serial.all)
        idx = data.find(marker, start)
        if idx >= 0:
            return data[start:]
        time.sleep(0.1)
    raise w.Fail(
        f"timeout waiting for {marker!r} after {start}: "
        f"{bytes(s.serial.all)[start:][-8000:]!r}"
    )


def key(s, qcode: str, hold: float = 0.25) -> None:
    s.qmp.send([{"type": "key", "data": {"down": True,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)
    s.qmp.send([{"type": "key", "data": {"down": False,
                "key": {"type": "qcode", "data": qcode}}}])
    time.sleep(hold)


def type_text(s, text: str) -> None:
    for ch in text:
        key(s, ch, 0.22)


# ---------------------------------------------------------------------------
# WAV analysis (same method as the existing audio gates)
# ---------------------------------------------------------------------------

def parse_wav(path: str) -> dict:
    data = open(path, "rb").read()
    if len(data) < 44 or data[:4] != b"RIFF" or data[8:12] != b"WAVE":
        fail(f"{path}: not a RIFF/WAVE file")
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
        fail(f"{path}: missing fmt/data chunk")
    tag, channels, rate, _byte_rate, align, bits = fmt
    if tag != 1:
        fail(f"{path}: format tag {tag}, want PCM (1)")
    if channels != 2 or bits != 16:
        fail(f"{path}: {channels}ch/{bits}bit, want 2ch/16bit")
    if align != channels * bits // 8 or rate < 8000 or rate > 192000:
        fail(f"{path}: implausible fmt {fmt}")
    if len(payload) < 4 * rate:
        fail(f"{path}: only {len(payload)} data bytes")
    samples = array.array("h")
    samples.frombytes(payload[: len(payload) & ~3])
    if sys.byteorder != "little":
        samples.byteswap()
    return {"path": path, "size": len(data), "channels": channels, "rate": rate,
            "bits": bits, "data_bytes": len(payload), "samples": samples}


def goertzel(values, start: int, n: int, freq: float, rate: int,
             stride: int = 2, ch: int = 0) -> float:
    omega = 2.0 * math.pi * freq / rate
    c = 2.0 * math.cos(omega)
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


def analyse_wav(path: str = WAV) -> tuple[list[str], dict]:
    failures: list[str] = []
    metrics: dict = {}
    try:
        if not os.path.exists(path):
            raise w.Fail(f"missing {path}")
        info = parse_wav(path)
        print(
            f"  WAV {info['path']} {info['size']} bytes, "
            f"{info['channels']}ch/{info['bits']}bit {info['rate']} Hz, "
            f"{info['data_bytes']} data bytes"
        )
        samples = info["samples"]
        rate = info["rate"]
        freqs = [1000.0, 440.0, 660.0, 523.0, 880.0, 392.0, 294.0]
        windows = window_bands(samples, rate, freqs)
        peaks = band_peaks(windows, freqs)
        peak = max(max(abs(v) for v in samples[::97]), 0)
        # sqrt(energy ratio) is an amplitude ratio for a pure tone.  The
        # kernel applies the 25% Master/copy gain in both the codec amp and the
        # PCM copy path, so the measured amplitude is ~6-9%, not 25%; the
        # existing audio gates therefore assert "measurably quieter", not a
        # linear percentage.
        vol1000 = math.sqrt(peaks[440.0] / max(peaks[1000.0], 1e-9))
        mute660 = math.sqrt(peaks[660.0] / max(peaks[1000.0], 1e-9))
        simple523 = math.sqrt(peaks[523.0] / max(peaks[1000.0], 1e-9))
        vol880 = math.sqrt(peaks[392.0] / max(peaks[880.0], 1e-9))
        mute294 = math.sqrt(peaks[294.0] / max(peaks[880.0], 1e-9))
        metrics = {
            "path": path,
            "size": info["size"],
            "rate": rate,
            "data_bytes": info["data_bytes"],
            "peak": peak,
            "p1000": peaks[1000.0], "p440": peaks[440.0],
            "p660": peaks[660.0], "p523": peaks[523.0],
            "p880": peaks[880.0], "p392": peaks[392.0],
            "p294": peaks[294.0],
            "pulse_vol25_ratio": vol1000,
            "pulse_mute_ratio": mute660,
            "pulse_simple_ratio": simple523,
            "alsa_vol25_ratio": vol880,
            "alsa_mute_ratio": mute294,
        }
        print(
            "  bands: 1k={:.0f} 440={:.0f} 660={:.0f} 523={:.0f} "
            "880={:.0f} 392={:.0f} 294={:.0f}; peak={}".format(
                peaks[1000.0], peaks[440.0], peaks[660.0], peaks[523.0],
                peaks[880.0], peaks[392.0], peaks[294.0], peak))
        print(
            "  ratios: libpulse vol25={:.2f} mute={:.3f} simple={:.3f} | "
            "libasound vol25={:.2f} mute={:.3f}".format(
                vol1000, mute660, simple523, vol880, mute294))
        if peak < 500:
            failures.append("wav: payload peak is too small (silent capture?)")
        for freq, name in ((1000.0, "libpulse 1 kHz"),
                           (440.0, "libpulse 440 Hz"),
                           (523.0, "libpulse-simple 523 Hz"),
                           (880.0, "libasound 880 Hz"),
                           (392.0, "libasound 392 Hz")):
            if peaks[freq] <= 0:
                failures.append(f"wav: {name} tone is missing")
        if not (0.02 <= vol1000 <= 0.50):
            failures.append(
                f"wav: libpulse 25% volume ratio {vol1000:.2f} is not "
                "measurably quieter (want <=0.50)")
        if mute660 > 0.10:
            failures.append(
                f"wav: libpulse muted 660 Hz is audible (ratio {mute660:.3f})")
        if simple523 < 0.05:
            failures.append(
                f"wav: pa_simple 523 Hz tone is missing (ratio {simple523:.3f})")
        if not (0.02 <= vol880 <= 0.50):
            failures.append(
                f"wav: libasound 25% volume ratio {vol880:.2f} is not "
                "measurably quieter (want <=0.50)")
        if mute294 > 0.10:
            failures.append(
                f"wav: libasound muted 294 Hz is audible (ratio {mute294:.3f})")
    except w.Fail as exc:
        failures.append(f"wav: {exc}")
    return failures, metrics


# ---------------------------------------------------------------------------
# Disk image
# ---------------------------------------------------------------------------

def make_image(work: str) -> str:
    required = [
        os.path.join(DISKBIN, "wayland-native"),
        os.path.join(DISKBIN, "ferrum-desktop"),
        os.path.join(DISKBIN, "greeter"),
        os.path.join(DISKBIN, "ferrum-session"),
        os.path.join(DISKBIN, "dm"),
        os.path.join(DISKBIN, "dm-auth"),
        os.path.join(DISKBIN, "dbusd"),
    ] + [os.path.join(PAM, n) for n in (
        "libpam.so.0", "libpam_unix.so", "libpam_permit.so", "libpam_deny.so",
        "libpam_limits.so", "libpam_env.so", "libpam_nologin.so",
    )]
    for p in required:
        if not os.path.exists(p):
            fail(f"missing build artifact {p}; run make test-audio-session")
    files = []
    for p in required:
        name = os.path.basename(p)
        if p.startswith(PAM):
            files.append((p, "/lib/" + name))
        else:
            files.append((p, "/bin/" + name))
    files += [
        (os.path.join(ROOT, "tests", "pam", "pam.d", "ferrum-dm"),
         "/etc/pam.d/ferrum-dm"),
        (os.path.join(ROOT, "tests", "pam", "limits.conf"),
         "/etc/security/limits.conf"),
        (os.path.join(ROOT, "tests", "pam", "environment"), "/etc/environment"),
        (os.path.join(ROOT, "tests", "audio", "alsa-min.conf"),
         "/etc/alsa-min.conf"),
    ]

    pulse_probe = pulse.build_probe()
    alsa_probe = alsa.build_probe()
    files += [(pulse_probe, "/bin/pulse-probe"),
              (alsa_probe, "/bin/alsa-probe")]
    seen = set()

    def stage_libs(binary: str) -> None:
        for src in pulse.ldd_paths(binary):
            real = os.path.realpath(src)
            base = os.path.basename(src)
            if base in seen:
                continue
            seen.add(base)
            guest = ("/lib64/" + base if base.startswith("ld-linux")
                     else "/lib/" + base)
            files.append((real, guest))

    stage_libs(pulse_probe)
    stage_libs(alsa_probe)
    libasound = alsa.find_lib("libasound.so.2.0.0") or alsa.find_lib("libasound.so.2")
    if libasound is None:
        fail("host libasound.so.2 not found")
    files.append((libasound, "/lib/libasound.so.2"))

    # 256-byte Pulse cookie readable by uid 1000 (both probe and server paths).
    good = bytes((i * 37 + 11) & 0xFF for i in range(256))
    cookie = os.path.join(work, "cookie")
    with open(cookie, "wb") as f:
        f.write(good)
    os.chmod(cookie, 0o644)
    files += [(cookie, "/etc/pulse/cookie"), (cookie, "/etc/pulse-cookie")]

    desc = (
        "[Desktop Entry]\n"
        "Name=Audio Session\n"
        "Comment=Unprivileged libpulse/libasound session proof\n"
        "Exec=/bin/audiosession\n"
        "TryExec=/bin/audiosession\n"
        "Type=Application\n"
        "DesktopNames=FerrumAudio;\n"
    )
    desc_path = os.path.join(work, "audio-session.desktop")
    with open(desc_path, "w", encoding="ascii") as f:
        f.write(desc)
    files.append((desc_path, "/usr/share/wayland-sessions/audio-session.desktop"))

    flag = os.path.join(work, "dm.enabled")
    with open(flag, "w", encoding="ascii") as f:
        f.write("1\n")
    files.append((flag, "/etc/ferrum/dm.enabled"))
    return build_disk(work, files)


# ---------------------------------------------------------------------------
# Run
# ---------------------------------------------------------------------------

def run_session(work: str, keep: bool, transcript: bytearray) -> dict:
    image = make_image(work)
    print(f"  image {image}", flush=True)
    extra = [
        "-audiodev", f"wav,id=snd0,path={WAV}",
        "-device", "intel-hda",
        "-device", "hda-duplex,audiodev=snd0,use-timer=off",
    ]
    s = w.Session(image, virtio=True, keep=keep, extra_qemu=extra)
    result: dict = {}
    try:
        s.start()
        boot = s.serial.read_until(b"ferrum:/# ", 700)
        transcript += boot
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")
        for marker in (b"hda: Intel HDA", b"hda: /dev/audio ready",
                       b"alsa: /dev/snd/controlC0 + pcmC0D0p + pcmC0D0c + timer ready",
                       b"pcmC0D0c is a sink-monitor loopback"):
            if marker not in boot:
                fail(f"boot log missing {marker.decode()}")
        print("  booted with HDA + WAV audiodev", flush=True)

        start = 0
        expect(s, b"dm: autostart enabled", start, 400)
        expect(s, b"DM-READY", start, 900)
        expect(s, b"DM-LOGIND-READY", start, 600)
        expect(s, b"WAYLAND-READY", start, 600)
        expect(s, b"GREETER-READY", start, 900)
        expect(s, b"GREETER-SESSION-ENTRY id=audio-session", start, 120)
        expect(s, b"GREETER-SESSION-ENTRY n=0 id=audio-session", start, 60)
        transcript += bytes(s.serial.all)
        print("  PASS greeter lists the audio session as the default", flush=True)

        # The greeter maps its toplevel after GREETER-READY; typing before the
        # compositor reports keyboard focus loses the first key (observed as
        # `user=errum`).  Wait for the focus event that follows the newest
        # GREETER-READY, then settle before typing.
        focus_end = time.time() + 60
        focused = False
        while time.time() < focus_end:
            data = bytes(s.serial.all)
            ready_at = data.rfind(b"GREETER-READY")
            if ready_at >= 0 and b"WAYLAND-INPUT keyboard-focus" in data[ready_at:]:
                focused = True
                break
            time.sleep(0.2)
        if not focused:
            print("  warning: no keyboard-focus marker; typing after settle",
                  flush=True)
        time.sleep(1.5)
        login = len(s.serial.all)
        type_text(s, "ferrum")
        key(s, "tab")
        type_text(s, "ferrum")
        key(s, "ret", 0.3)
        expect(s, b"DM-AUTH-OK user=ferrum uid=1000", login, 900)
        print("  PASS PAM authenticated ferrum (uid 1000)", flush=True)
        expect(s, b"DM-SESSION-START user=ferrum uid=1000 session=audio-session",
               login, 180)
        expect(s, b"DM-LOGIND-SESSION", login, 180)
        expect(s, b"SESSION-START id=audio-session", login, 600)
        expect(s, b"AUDIO-SESSION-START uid=1000 gid=1000", login, 600)
        expect(s, b"AUDIO-SESSION-UID-OK uid=1000 gid=1000", login, 120)
        print("  PASS logind session execs audiosession as uid 1000", flush=True)

        expect(s, b"AUDIO-SESSION-PULSE-SOCKET-OK", login, 600)
        # While the audio session is alive, loginctl must see the uid-1000
        # session.  The guest program holds an 8 s login window first.
        lstart = len(s.serial.all)
        s.serial.send("run /bin/loginctl list-sessions")
        expect(s, b"LOGINCTL-SESSIONS count=1", lstart, 240)
        text = bytes(s.serial.all)[lstart:]
        if b"uid=1000" not in text or b"user=ferrum" not in text:
            fail("loginctl did not show the uid-1000 ferrum session: "
                 + repr(text[-2000:]))
        transcript += bytes(s.serial.all)
        print("  PASS loginctl shows the live uid-1000 session", flush=True)

        expect(s, b"AUDIO-SESSION-PULSE-SERVER-EXIT exit=0", login, 600)
        print("  PASS unprivileged PulseAudio server exited cleanly", flush=True)
        expect(s, b"AUDIO-SESSION-DONE status=0 failures=0", login, 600)
        transcript += bytes(s.serial.all)
        print("  PASS audiosession completed every unprivileged check", flush=True)

        text = bytes(s.serial.all)[login:]
        must = [
            b"AUDIO-SESSION-STAT path=audio mode=0",
            b"AUDIO-SESSION-STAT path=audioctl mode=0",
            b"AUDIO-SESSION-STAT path=controlC0 mode=0",
            b"AUDIO-SESSION-STAT path=pcmC0D0p mode=0",
            b"AUDIO-SESSION-STAT path=pcmC0D0c mode=0",
            b"AUDIO-SESSION-STAT path=timer mode=0",
            b"AUDIO-SESSION-OPEN path=controlC0",
            b"AUDIO-SESSION-OPEN path=pcmC0D0p",
            b"AUDIO-SESSION-OPEN path=pcmC0D0c",
            b"AUDIO-SESSION-OPEN path=audio",
            b"AUDIO-SESSION-BUSY path=pcmC0D0p first=",
            b"AUDIO-SESSION-BUSY path=pcmC0D0c first=",
            b"AUDIO-SESSION-MIXER-SECOND first=",
            b"PULSE-PROBE-UID uid=1000 gid=1000",
            b"ALSA-PROBE-UID uid=1000 gid=1000",
            b"AUDIO-SESSION-CLIENT tag=libpulse-play-1000",
            b"AUDIO-SESSION-CLIENT tag=libpulse-play-440-vol25",
            b"AUDIO-SESSION-CLIENT tag=libpulse-play-660-mute",
            b"AUDIO-SESSION-CLIENT tag=libpulse-simple-523",
            b"AUDIO-SESSION-CLIENT tag=libpulse-exit-daemon",
            b"AUDIO-SESSION-CLIENT tag=libasound-play-880",
            b"AUDIO-SESSION-CLIENT tag=libasound-play-392-vol25",
            b"AUDIO-SESSION-CLIENT tag=libasound-play-294-mute",
            b"AUDIO-SESSION-PULSE-SERVER-EXIT exit=0",
        ]
        for marker in must:
            if marker not in text:
                fail(f"audio session transcript missing {marker.decode()}")
        # The EBUSY marker itself carries `expect=-16`; do not accept a
        # transcript that recorded a different errno.
        if text.count(b"AUDIO-SESSION-BUSY path=pcmC0D0p first=") != 1:
            fail("expected exactly one pcmC0D0p EBUSY probe")
        if b"AUDIO-SESSION-BUSY path=pcmC0D0p first=" in text:
            seg = text.split(b"AUDIO-SESSION-BUSY path=pcmC0D0p ", 1)[1]
            seg = seg.split(b"AUDIO-SESSION-BUSY", 1)[0]
            if b"expect=-16" not in seg or b"second=-16" not in seg:
                fail("pcmC0D0p second open did not report EBUSY -16: " + repr(seg[:200]))
        if b"AUDIO-SESSION-BUSY path=pcmC0D0c first=" in text:
            seg = text.split(b"AUDIO-SESSION-BUSY path=pcmC0D0c ", 1)[1]
            seg = seg.split(b"AUDIO-SESSION-BUSY", 1)[0]
            if b"expect=-16" not in seg or b"second=-16" not in seg:
                fail("pcmC0D0c second open did not report EBUSY -16: " + repr(seg[:200]))
        if b"PULSE-SERVER-READY" in text:
            seg = text.split(b"PULSE-SERVER-READY", 1)[1].split(b"\n", 1)[0]
            if b"uid=1000" not in seg or b"gid=1000" not in seg:
                fail("native PulseAudio server did not report uid/gid 1000: "
                     + repr(seg[:200]))
        print("  PASS every marker: root-owned 0666 nodes, uid 1000 opens, "
              "EBUSY, libpulse, libasound", flush=True)

        # Clean guest shutdown so QEMU finalises the WAV header.
        s.serial.send("shutdown")
        try:
            s.proc.wait(120)
        except subprocess.TimeoutExpired:
            fail("guest did not shut down after the audio session")
        result["qemu_status"] = s.proc.returncode
        result["qemu_stderr"] = s.qemu_tail()
        if b"Failed to" in bytes(s.serial.all):
            result.setdefault("warnings", []).append("serial contains 'Failed to'")
    finally:
        # The Wayland harness keeps the whole stream in `serial.all`; save one
        # copy, not the boot line plus every earlier snapshot.
        transcript[:] = bytes(s.serial.all)
        s.stop()
    return result


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--capture", default=DEFAULT_EVIDENCE)
    args = ap.parse_args()
    for p in (BIOS, os.path.join(BUILD, "ffs2.img"),
              os.path.join(BUILD, "kernel.bin")):
        if not os.path.exists(p):
            fail(f"missing {p}; run make")
    base = os.environ.get("TEST_TMPDIR") or "/tmp"
    work = tempfile.mkdtemp(prefix="ferrum-audio-session-", dir=base)
    transcript = bytearray()
    started = time.time()
    ok = False
    failures: list[str] = []
    metrics: dict = {}
    result: dict = {}
    try:
        result = run_session(work, args.keep, transcript)
        failures, metrics = analyse_wav()
        ok = not failures
    except w.Fail as exc:
        failures = [str(exc)]
    except Exception as exc:  # noqa: BLE001 - gate must report, not traceback
        failures = [f"{type(exc).__name__}: {exc}"]
    finally:
        elapsed = time.time() - started
        for f in failures:
            print(f"  FAIL {f}")
        if os.path.exists(WAV):
            shutil.copyfile(WAV, os.path.join(work, "audio-session.wav"))
        os.makedirs(args.capture, exist_ok=True)
        with open(os.path.join(args.capture, "serial.txt"), "wb") as f:
            f.write(bytes(transcript))
        summary = {
            "gate": "test-audio-session",
            "date": "2026-12-02",
            "elapsed_seconds": round(elapsed, 1),
            "ok": ok,
            "failures": failures,
            "qemu_stderr_tail": result.get("qemu_stderr", ""),
            "wav": metrics,
            "transcript": "serial.txt",
        }
        with open(os.path.join(args.capture, "analysis.json"), "w",
                  encoding="utf-8") as f:
            json.dump(summary, f, indent=2, sort_keys=True)
            f.write("\n")
        log = "\n".join([
            "test-audio-session",
            f"elapsed {elapsed:.1f}s",
            f"wav {WAV}",
            json.dumps(metrics, indent=2, sort_keys=True),
            "FAILURES:",
            *failures,
        ])
        with open(LOG, "w", encoding="utf-8") as f:
            f.write(log + "\n")
        if not ok:
            tail = bytes(transcript)[-12000:]
            print("  serial tail:")
            print(tail.decode("utf-8", "replace"))
        print(f"  evidence {args.capture}")
        if args.keep:
            print(f"  kept {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    if ok:
        print("  PASS unprivileged DM session audio (uid 1000) + WAV analysis")
        return 0
    print(f"  FAILED: {', '.join(failures)}")
    return 1


if __name__ == "__main__":
    sys.exit(main())
