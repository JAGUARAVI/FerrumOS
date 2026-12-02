#!/usr/bin/env python3
"""Truthful host detection for the QEMU virgl path.

The desktop gates need three independent facts before they may boot a
``virtio-gpu-gl-pci`` guest and claim GPU rendering:

* QEMU advertises the ``virtio-gpu-gl-pci`` device and the ``egl-headless``
  display backend;
* an openable DRM render node exists (normally ``/dev/dri/renderD128``,
  provided by the ``vgem`` module on a host without a GPU); and
* a disposable ``virtio-gpu-gl-pci`` QEMU actually stays alive with the
  renderer initialised (otherwise QEMU exits during virglrenderer setup).

``probe()`` returns a :class:`Caps` record with those facts and a factual
reason string.  A caller must not treat a failed probe as GPU evidence: the
GNOME/Hyprland gates fall back to 2D + softpipe and print the reason, while
``FERRUM_GPU=require`` turns the fallback into a hard failure.

The host-side setup itself is explicit and reversible:
``tools/gpu-virgl-host.sh enable|disable|status``.
"""
from __future__ import annotations

import glob
import os
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass, field

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
QEMU_SLOTS = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
HELPER = os.path.join(ROOT, "tools", "gpu-virgl-host.sh")


@dataclass
class Caps:
    qemu: str | None = None
    has_device: bool = False
    has_egl_headless: bool = False
    render_nodes: list[str] = field(default_factory=list)
    render_node: str | None = None
    denied: list[str] = field(default_factory=list)
    virgl_init: bool = False
    reason: str = ""
    qemu_error: str = ""

    @property
    def ok(self) -> bool:
        return (self.has_device and self.has_egl_headless and
                self.render_node is not None and self.virgl_init)

    def qemu_display_args(self, firmware_scanout: bool = True) -> list[str]:
        """QEMU display/device arguments for a GL-enabled guest.

        QEMU 8.2's egl-headless backend cannot screendump a GL-texture
        scanout.  The desktop gates therefore keep the emulated VGA as a
        firmware framebuffer for QMP pixel capture and force the native
        compositor onto it (`wayland-native --fb`); the virtio-gpu-gl device
        is the virgl 3D render node, not the scanout.  With
        ``firmware_scanout=False`` the device is the only display and QMP is
        unavailable, which is what the raw virgl gates use.
        """
        if firmware_scanout:
            return ["-display", "egl-headless", "-vga", "std",
                    "-device", "virtio-gpu-gl-pci"]
        return ["-display", "egl-headless", "-vga", "none",
                "-device", "virtio-gpu-gl-pci"]

    def summary(self) -> str:
        node = self.render_node or "(none)"
        return (f"qemu={os.path.basename(self.qemu or 'qemu')} "
                f"device={self.has_device} egl-headless={self.has_egl_headless} "
                f"render_node={node} virgl_init={self.virgl_init}")


_cache: Caps | None = None


def qemu_binary() -> str | None:
    if os.access(QEMU_SLOTS, os.X_OK):
        return QEMU_SLOTS
    return shutil.which("qemu-system-x86_64")


def setup_hint() -> str:
    return (f"host virgl unavailable; run `{HELPER} enable` "
            "(loads vgem and opens the render node) or use the 2D fallback")


def _probe_virgl_init(qemu: str) -> tuple[bool, str]:
    """Start a disposable GL guest and require QEMU to stay alive."""
    probe = [qemu, "-M", "q35", "-m", "256", "-display", "egl-headless",
             "-device", "virtio-gpu-gl-pci", "-S", "-monitor", "none",
             "-serial", "none"]
    p = subprocess.Popen(probe, stdout=subprocess.DEVNULL,
                         stderr=subprocess.PIPE)
    time.sleep(2.0)
    if p.poll() is not None:
        err = p.stderr.read(8192).decode("utf-8", "replace").strip()
        first = err.splitlines()[0] if err else f"exit {p.returncode}"
        return False, first
    p.terminate()
    try:
        p.wait(5)
    except subprocess.TimeoutExpired:
        p.kill()
    return True, ""


def probe(use_cache: bool = True) -> Caps:
    """Detect the render node and a live QEMU virglrenderer.

    Never raises for a missing host feature; the caller decides whether that
    is a skip/fallback or a hard failure.
    """
    global _cache
    if use_cache and _cache is not None:
        return _cache
    caps = Caps()
    qemu = qemu_binary()
    caps.qemu = qemu
    if not qemu:
        caps.reason = "qemu-system-x86_64 is not installed"
        _cache = caps
        return caps
    dev = subprocess.run([qemu, "-device", "help"], capture_output=True,
                         text=True)
    caps.has_device = "virtio-gpu-gl-pci" in dev.stdout
    disp = subprocess.run([qemu, "-display", "help"], capture_output=True,
                          text=True)
    caps.has_egl_headless = "egl-headless" in disp.stdout
    caps.render_nodes = sorted(glob.glob("/dev/dri/renderD*"))
    for node in caps.render_nodes:
        try:
            fd = os.open(node, os.O_RDWR | os.O_CLOEXEC)
        except OSError as e:
            caps.denied.append(f"{node}: {e.strerror}")
            continue
        os.close(fd)
        caps.render_node = node
        break
    reasons = []
    if not caps.has_device:
        reasons.append("QEMU has no virtio-gpu-gl-pci device")
    if not caps.has_egl_headless:
        reasons.append("QEMU has no egl-headless display backend")
    if not caps.render_nodes:
        reasons.append("no /dev/dri/renderD* render node")
    elif caps.render_node is None:
        reasons.append("no openable render node: " + "; ".join(caps.denied))
    if not reasons:
        caps.virgl_init, caps.qemu_error = _probe_virgl_init(qemu)
        if not caps.virgl_init:
            reasons.append("QEMU egl-headless virtio-gpu-gl init failed: " +
                           caps.qemu_error)
    caps.reason = "; ".join(reasons)
    if reasons:
        caps.reason += " (" + setup_hint() + ")"
    _cache = caps
    return caps


def mode_from_env(default: str = "auto") -> str:
    """Read FERRUM_GPU: auto (default), require, off/2d."""
    mode = os.environ.get("FERRUM_GPU", default).strip().lower()
    if mode not in ("auto", "require", "off", "2d", "softpipe"):
        return default
    return "2d" if mode in ("off", "2d", "softpipe") else mode


def pick(mode: str | None = None) -> tuple[str, Caps]:
    """Return ("gl"|"2d", caps) and enforce FERRUM_GPU=require."""
    mode = (mode or mode_from_env()).strip().lower()
    if mode in ("off", "2d", "softpipe"):
        mode = "2d"
    caps = probe()
    if mode == "2d":
        return "2d", caps
    if caps.ok:
        return "gl", caps
    if mode == "require":
        raise RuntimeError("FERRUM_GPU=require but " + caps.reason)
    return "2d", caps
