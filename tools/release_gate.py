#!/usr/bin/env python3
"""Run the FerrumOS alpha release gate sequentially and record evidence.

The release gate is intentionally explicit: a target that was not run is not
a pass.  Each target gets its own log and the summary records the exact
command, start/end time, exit status and log path.  The runner refuses to
start while another QEMU guest is alive unless --allow-concurrent is passed.

Usage:
  python3 tools/release_gate.py --list
  python3 tools/release_gate.py                 # all alpha targets
  python3 tools/release_gate.py --only core net auth verify
  python3 tools/release_gate.py --profile quick
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import shutil
import subprocess
import sys
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "build", "release-gate")
SLOTS = "/tmp/ferrum-release-gate-slots"

# (name, make target, required for alpha, timeout seconds, description)
TARGETS = [
    ("core", "test", True, 3600, "mock selftest + BIOS/UEFI serial suite"),
    ("verify", "verify", True, 300, "BIOS/UEFI image layout and content"),
    ("pmm", "test-pmm", True, 1800, "buddy PMM, reservations, 12 GiB path"),
    ("smp", "test-smp", True, 3600, "four-CPU SMP, IPI/TLB shootdown"),
    ("fs", "test-fs", True, 3600, "ATA/FFS2/FAT32 scratch mounts"),
    ("ext4", "test-ext4", True, 1800, "ext2/ext3/ext4 read-only mounts"),
    # Two full guest boots (BIOS + UEFI) across six images, each with host
    # fsck/mdir/mtype oracles run first, so this needs more than the usual
    # budget: it finished its 125 checks per firmware at ~2400 s and the
    # timeout then killed it after the pass line had already printed.
    ("fat12-16", "test-fat12-16", True, 3600,
     "FAT12/FAT16 read-only mounts beside FAT32"),
    ("linux-xproc", "test-linux-xproc", True, 2400,
     "cross-process memfd + SCM_RIGHTS handoff"),
    ("ffs2", "test-ffs2", True, 3600, "host + kernel FFS2 read/write"),
    ("4kn", "test-4kn", True, 1800, "4Kn logical-sector GPT/MBR/FAT32/FFS2"),
    ("ffs2-rw", "test-ffs2-rw", False, 3600, "FFS2 COW/power-cut matrix"),
    ("auth", "test-auth", True, 3600, "host auth primitives + login/su/passwd"),
    ("linux", "test-linux", True, 3600, "static/dynamic glibc + Linux ABI"),
    ("procsys", "test-procsys", True, 1800,
     "live /proc and /sys files, lifetimes and errno"),
    # Proves cross-process MAP_SHARED memfd coherence with real forks.  This
    # is the shape a compositor frame bridge uses (one process holds a live
    # mapping while another writes it), which neither ipc.c nor
    # xproc_memfd.c could see.
    ("linux-shm-xproc", "test-linux-shm-xproc", True, 2400,
     "cross-process MAP_SHARED memfd coherence"),
    ("threads", "test-threads", True, 1800, "glibc pthreads"),
    ("exec", "test-exec", True, 1800, "exec/credentials/argv limits"),
    ("nativeabi", "test-nativeabi", True, 1800, "native ABI v2 checks"),
    ("nativedyn", "test-nativedyn", True, 1800, "static/PIE/dynamic native spawn"),
    ("nativefork", "test-nativefork", True, 1800, "native fork/threads/COW"),
    ("aslr", "test-aslr", True, 1800, "Linux ASLR shapes"),
    ("security", "test-security", True, 1800, "seccomp/namespace/security probes"),
    ("net", "test-net", True, 3600, "IPv4/DHCP/DNS/TCP/HTTP"),
    ("net-e1000e", "test-net-e1000e", True, 1800, "e1000e driver path"),
    ("net-msix", "test-net-msix", True, 1800, "e1000e MSI-X + checksum offload"),
    ("net-vlan", "test-net-vlan", True, 2400, "two NICs + 802.1Q VLAN isolation"),
    ("net-rtl8139", "test-net-rtl8139", True, 1800, "native RTL8139"),
    ("net-link", "test-net-link", True, 1800, "link-state/DHCP recovery"),
    ("virtio-net", "test-virtio-net", True, 1800, "modern virtio-net"),
    ("net-sockets", "test-net-sockets", True, 1800, "socket/poll paths"),
    ("ipv6", "test-ipv6", True, 1800, "IPv6 NDP/SLAAC/AF_INET6"),
    ("ipv4-frag", "test-ipv4-frag", True, 1800, "IPv4 fragment/reassembly"),
    ("ffs2-snap", "test-ffs2-snap", False, 1800, "FFS2 snapshots"),
    ("largefile", "test-largefile", False, 1800, "FFS2 >256 MiB files"),
    ("irq", "test-irq", True, 1800, "IOAPIC + MSI/MSI-X"),
    ("usb", "test-usb", True, 1800, "xHCI HID/root ports"),
    ("usb-hub", "test-usb-hub", False, 1800, "USB 2.0 hub HID"),
    ("usb-storage", "test-usb-storage", False, 1800, "USB BOT storage"),
    ("wifi", "test-wifi", True, 1800, "AR9271 M0 host + no-device boot"),
    ("shell", "test-shell", True, 1800, "native shell/pipelines"),
    ("shell-edit", "test-shell-edit", True, 1800, "line editor/history"),
    ("bash", "test-bash-plugins", True, 1800, "dash/BusyBox through Linux ABI"),
    ("userland", "test-userland", True, 1800, "edit/coreutils/pager"),
    ("larp", "test-larp", True, 1800,
     "/bin/larp prints live kernel facts, non-claims and --json"),
    ("status", "test-status", True, 1800,
     "/bin/status prints live usage, network, sessions, audit and --json"),
    ("tui", "test-tui", True, 1800,
     "/bin/htop and /bin/flex through PTYs, keys and termios restore"),
    ("pkg-host", "test-pkg-host", True, 900, ".fpkg builder + v2 index host tests"),
    ("pkg", "test-pkg", True, 1800, ".fpkg install/list/remove"),
    # The native SDK is a shipped claim: `make` builds the C/C++/Rust
    # toolchain into the tree and the samples are staged into /bin.  It was
    # not in this gate at all, so a release could ship a broken SDK while
    # every other suite stayed green.
    ("sdk", "test-sdk", True, 1800, "native C/C++/Rust SDK host gate"),
    ("sdk-shipped", "test-sdk-shipped", True, 1800, "SDK samples staged in /bin"),
    # The SDK's headline claim is that programs compile *inside* FerrumOS.
    # test-sdk-full runs the host gate, the BIOS+UEFI guest gate, the in-guest
    # TinyCC gate, the musl/libc++/pthreads runtime gate and the Rust std
    # gate, so a release cannot ship a broken in-guest compiler.
    ("sdk-full", "test-sdk-full", True, 5400,
     "full SDK: in-guest TinyCC, musl/libc++/pthreads, Rust std (BIOS+UEFI)"),
    # 0.1.2 blocker gates: every one of these was a named requirement or a
    # merged subsystem that previously had no release-gate row.
    ("pam", "test-pam", True, 2400,
     "native libpam.so.0 + six modules + a real dynamically linked client"),
    ("dm", "test-dm", True, 3000,
     "graphical greeter -> PAM -> kernel/logind session -> desktop -> logout"),
    ("dm-sddm", "test-dm-sddm", True, 3600,
     "typed SDDM-class greeter -> installed session chooser -> Sway/GTK -> logout"),
    ("dm-x11", "test-dm-x11", True, 3600,
     "display-manager X11/Xwayland session, teardown and QMP pixels"),
    ("gnome", "test-gnome", False, 5400,
     "real GNOME Shell 46 mapped/painted nested on the native compositor"),
    ("dbus-full", "test-dbus-full", True, 2400,
     "broker + real libdbus client + activation + Properties + notifications"),
    ("pulse", "test-pulse", True, 2400,
     "native PulseAudio protocol + real libpulse + in-tree client + WAV"),
    ("pkg-repo", "test-pkg-repo", True, 2400,
     "local repository client, resolver, installed.db and transaction lock"),
    ("egl", "test-egl", True, 3000,
     "render node + Mesa softpipe EGL/GLES2 + GBM/KMS + wl_shm scanout"),
    ("virgl", "test-virgl", True, 2400,
     "Mesa virgl 3D UAPI, context and submit path (SKIP if host lacks virglrenderer)"),
    ("drm", "test-drm", True, 1800,
     "DRM render node, virtgpu UAPI and master/child event paths"),
    ("audio", "test-audio", True, 2400,
     "HDA playback + software mixer verified by QEMU WAV capture"),
    ("audio-alsa", "test-audio-alsa", True, 2400,
     "ALSA /dev/snd UAPI + real libasound client playback"),
    ("toolchain", "test-toolchain", True, 5400,
     "in-guest Clang/LLVM, Python, Node and rustc compile/run"),
    ("exfat", "test-exfat", True, 2400,
     "exFAT read/write + fsck.exfat/host-reader oracles"),
    ("ntfs", "test-ntfs", True, 2400,
     "NTFS read-only + ntfscat/ntfsls/ntfsinfo fixtures"),
    ("fonts", "test-fonts", True, 600, "system fonts, fontconfig aliases, licenses"),
    ("name-max", "test-name-max", True, 2400, "255-byte VFS names listed and read"),
    ("vfs-dynamic", "test-vfs-dynamic", True, 1800, "growable node cache / mount table"),
    ("settings", "test-settings", True, 1800, "settings CLI/store/network apply"),
    ("settings-gui", "test-settings-gui", True, 2400, "native Settings GUI + QMP apply/theme"),
    ("vfs-tools", "test-vfs-tools", True, 1800, "chmod/chown/ln/stat + FFS2 metadata"),
    ("browser", "test-browser", True, 2400, "native browser HTML/CSS/HTTP"),
    ("browser-native", "test-browser-native", True, 2400, "native browser ABI/JS"),
    ("browser-native-abi", "test-browser-native-abi", True, 600, "native-only browser ELF guard"),
    ("browser-tls", "test-browser-tls", True, 2400, "rustls TLS trust/redirect/recovery"),
    ("browser-http2", "test-browser-http2", True, 2400, "HTTP/2 + HPACK host/guest"),
    ("browser-external", "test-browser-external", True, 2400,
     "live external HTTPS (example.com) through the native stack"),
    ("browser-desktop", "test-browser-desktop", True, 1800, "browser Wayland toplevel"),
    ("webview", "test-webview", True, 1800, "chrome-less native webview component"),
    ("desktop", "test-desktop", True, 1800, "native desktop shell"),
    ("de", "test-de", True, 3600,
     "session chooser + .fpkg DE packages + real Sway/GTK3 session"),
    ("x11", "test-x11", True, 3600,
     "X11/Xwayland rootless server + WM/probe/xeyes on the native compositor"),
    ("wayland", "test-wayland", True, 2400, "wl_shm/xdg compositor"),
    ("tiling", "test-wayland-tiling", True, 1800, "opt-in tiling M1"),
    ("wayland-native", "test-wayland-native", True, 1800, "native AF_UNIX/SCM_RIGHTS/memfd/DRM/evdev client"),
    ("libwayland", "test-libwayland", True, 1800, "real libwayland-client proof"),
    ("clipboard", "test-wayland-clipboard", False, 1200, "text clipboard/pipe handoff"),
    ("dbus", "test-dbus", False, 1200, "D-Bus broker/login1 subset"),
    ("nativepty", "test-nativepty", False, 1200, "native PTY/session"),
    ("nativejs", "test-nativejs", False, 2400, "Boa ES2024 runtime"),
    ("dom", "test-dom", False, 2400, "Boa DOM + browser paint"),
    ("firefox-window", "test-firefox-window", True, 3600,
     "real Firefox non-headless about:blank"),
    # Required for 0.1.2: the page-cache reclaim fix (mmapfix) makes the
    # non-headless window render a real local page in a sandboxed content
    # process.  The gate is unchanged and must pass; no single-process
    # fallback and no pixel exemption.
    ("firefox-window-page", "test-firefox-window-page", True, 3600,
     "real Firefox local page pixels + sandboxed content process"),
    ("firefox-window-net", "test-firefox-window-net", True, 3600,
     "real Firefox HTTP->HTTPS loopback + rejected-certificate gate"),
    ("docs", "check-docs", True, 300, "documentation links/claims"),
]

QUICK = ["core", "verify", "auth", "net", "net-e1000e", "shell",
         "browser-native", "desktop", "wayland", "tiling", "larp", "status", "tui", "docs"]


def log(msg: str) -> None:
    print(f"release-gate: {msg}", flush=True)


def qemu_alive() -> list[str]:
    try:
        r = subprocess.run(["pgrep", "-af", "qemu-system-x86_64"],
                           text=True, capture_output=True, check=False)
    except OSError:
        return []
    return [ln for ln in r.stdout.splitlines() if ln.strip()]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--profile", choices=("alpha", "quick"), default="alpha")
    ap.add_argument("--only", nargs="*", default=None)
    ap.add_argument("--skip", nargs="*", default=[])
    ap.add_argument("--timeout", type=int, default=0,
                    help="override per-target timeout; 0 keeps the table")
    ap.add_argument("--allow-concurrent", action="store_true")
    ap.add_argument("--keep-going", action="store_true",
                    help="continue after a failed target")
    ap.add_argument("--out", default=OUT)
    a = ap.parse_args()

    selected = TARGETS
    if a.profile == "quick":
        wanted = set(QUICK)
        selected = [t for t in TARGETS if t[0] in wanted]
    if a.only:
        wanted = set(a.only)
        unknown = wanted - {t[0] for t in TARGETS}
        if unknown:
            log("unknown targets: " + ", ".join(sorted(unknown)))
            return 2
        selected = [t for t in TARGETS if t[0] in wanted]
    skip = set(a.skip)
    selected = [t for t in selected if t[0] not in skip]

    if a.list:
        for name, target, required, timeout, desc in TARGETS:
            print(f"{name:20s} make {target:24s} "
                  f"{'required' if required else 'optional':8s} {desc}")
        return 0

    active = qemu_alive()
    if active and not a.allow_concurrent:
        log("another QEMU is active; refusing to interfere")
        for line in active[:4]:
            log("  " + line[:180])
        log("wait for the builders to finish, or pass --allow-concurrent")
        return 3

    out = os.path.abspath(a.out)
    os.makedirs(out, exist_ok=True)
    env = dict(os.environ)
    env.update({
        "QEMU_SLOTS": "1",
        "QEMU_SLOT_DIR": SLOTS,
        # Respect an explicit TEST_TMPDIR: a 16-core KVM host often has a
        # small /tmp tmpfs but a large /dev/shm, and the Firefox/toolchain
        # images need the space.
        "TEST_TMPDIR": os.environ.get("TEST_TMPDIR", "/tmp"),
        "PATH": os.path.expanduser("~/.cargo/bin") + ":/usr/sbin:" + env.get("PATH", ""),
    })
    summary = {
        "started": dt.datetime.now(dt.timezone.utc).isoformat(),
        "profile": a.profile,
        "targets": [],
        "passed": 0,
        "failed": 0,
        "skipped": 0,
    }
    failed = False
    for name, target, required, timeout, desc in selected:
        log(f"=== {name}: make {target} ({desc})")
        log_path = os.path.join(out, name + ".log")
        t0 = time.time()
        with open(log_path, "wb") as f:
            try:
                r = subprocess.run(["make", target], cwd=ROOT, env=env,
                                   stdout=f, stderr=subprocess.STDOUT,
                                   timeout=a.timeout or timeout, check=False)
                rc = r.returncode
            except subprocess.TimeoutExpired:
                rc = 124
                f.write(b"\nrelease-gate: TIMEOUT\n")
            except OSError as e:
                rc = 125
                f.write(f"\nrelease-gate: exec error: {e}\n".encode())
        elapsed = round(time.time() - t0, 1)
        ok = rc == 0
        summary["targets"].append({
            "name": name, "make": target, "required": required,
            "description": desc, "exit": rc, "ok": ok,
            "seconds": elapsed, "log": os.path.relpath(log_path, ROOT),
        })
        if ok:
            summary["passed"] += 1
            log(f"PASS {name} ({elapsed:.1f}s)")
        else:
            summary["failed"] += 1
            failed = True
            log(f"FAIL {name} exit={rc} ({elapsed:.1f}s): {log_path}")
            try:
                with open(log_path, "r", errors="replace") as f:
                    tail = f.readlines()[-20:]
                for line in tail:
                    sys.stderr.write("  " + line)
            except OSError:
                pass
            if required and not a.keep_going:
                break
    summary["finished"] = dt.datetime.now(dt.timezone.utc).isoformat()
    summary["ok"] = summary["failed"] == 0
    summary_path = os.path.join(out, "summary.json")
    with open(summary_path, "w") as f:
        json.dump(summary, f, indent=2, sort_keys=True)
        f.write("\n")
    # A plain-text companion is what RELEASE-NOTES.md consumes; keeping it
    # next to the JSON means the notes cannot drift from the machine record.
    text_path = os.path.join(out, "summary.txt")
    text = [
        f"FerrumOS release gate ({summary['profile']} profile)",
        f"started {summary['started']}  finished {summary['finished']}",
        f"{summary['passed']} passed, {summary['failed']} failed",
        "",
    ]
    for t in summary["targets"]:
        status = "PASS" if t["ok"] else "FAIL"
        text.append(
            f"{status:4s} {t['name']:20s} make {t['make']:26s} "
            f"{t['seconds']:8.1f}s  {t['description']}")
    text += ["", "Machine record: " + os.path.relpath(summary_path, ROOT), ""]
    with open(text_path, "w") as f:
        f.write("\n".join(text))
    log(f"summary: {summary_path} and {text_path} "
        f"({summary['passed']} passed, {summary['failed']} failed)")
    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())
