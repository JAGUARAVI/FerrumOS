#!/usr/bin/env python3
"""FerrumOS Hyprland session gate.

This gate installs the real `ferrum-hyprland` package from a local .fpkg
repository with the guest `pkg` manager, asks the DM-facing `ferrum-session`
launcher to start the Hyprland descriptor, and proves:

  * the .desktop entry parses and is listed as available;
  * Hyprland 0.42 + Aquamarine start nested in the native wl_shm compositor;
    the parent has no linux-dmabuf, so Aquamarine allocates wl_shm output
    buffers and Hyprland's GLES renderer reads its FBO back into them;
  * Hyprland maps an xdg_toplevel in the native compositor (serial marker);
  * the GTK session client maps inside Hyprland;
  * QMP pixels show Hyprland's own background and the client's two-colour
    quadrants;
  * QMP pointer and keyboard events reach the client through the native
    compositor -> Aquamarine -> Hyprland -> GTK chain;
  * the client exits and the session compositor/parent are reaped cleanly;
  * the installed package set survives a real reboot.

The renderer is selected from facts: a virtio-gpu-gl guest with an openable
`/dev/dri/renderD128` and the staged `virtio_gpu_dri.so` runs Hyprland's
EGL/GLES renderer as `virgl` on that render node and reads the output FBO
back into Aquamarine's `wl_shm` swapchain (the parent has no dmabuf import).
Without a render node the session keeps the documented Mesa softpipe
fallback.  `make test-de-hyprland` requires `renderer=virgl` in a GPU boot and
`SESSION-GPU mode=softpipe` in a forced 2D boot.  This is GPU rendering with
CPU readback presentation, not DRM scanout, dmabuf presentation or a
physical-hardware claim.  The session is not Xwayland-enabled (Hyprland is
built with -Dxwayland=disabled in this lane).

Usage:
    tests/desktop/de_hyprland_test.py [--keep] [--skip-packages] [--image IMG]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
sys.path.insert(0, os.path.join(ROOT, "tests", "wayland"))
sys.path.insert(0, os.path.join(ROOT, "tests", "gpu"))
import wayland_test as w  # noqa: E402
import virgl_host  # noqa: E402
import de_packages as de  # noqa: E402

FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
NATIVE = os.path.join(BUILD, "diskbin", "wayland-native")
SESSION = os.path.join(BUILD, "user", "session.elf")
PKG = os.path.join(BUILD, "user", "pkg.elf")
LAUNCH = os.path.join(BUILD, "de-launch")
CLIENT = os.path.join(BUILD, "de-session-client")
PACKAGES = os.path.join(BUILD, "packages")
MESA = os.environ.get("FERRUM_MESA_BUILD", os.path.join(BUILD, "mesa-host"))
LOG = os.environ.get("DE_HYPRLAND_LOG",
                     os.path.join(BUILD, "de-hyprland-test.log"))

RUST_FLAGS = [
    "--edition", "2021", "--crate-type", "bin",
    "--target", "x86_64-unknown-linux-gnu",
    "-C", "opt-level=2", "-C", "panic=abort", "-C", "debuginfo=0",
    "-C", "strip=debuginfo", "-C", "codegen-units=1",
    "-C", "relocation-model=static", "-C", "code-model=large",
    "-C", "no-redzone=yes", "-C", "force-frame-pointers=no",
    "-C", f"link-arg=-T{os.path.join(ROOT, 'user/user.ld')}",
    "-C", "link-arg=-nostdlib", "-C", "link-arg=-no-pie",
    "-C", "link-arg=-Wl,--no-dynamic-linker",
    "-C", "link-arg=-Wl,--build-id=none",
    "-C", "link-arg=-Wl,-z,noexecstack",
    "-C", "link-arg=-Wl,--gc-sections",
]


class Fail(Exception):
    pass


def out(msg: str = "") -> None:
    print(msg, flush=True)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(msg + "\n")


def run(cmd: list[str], *, timeout: float = 1800, quiet: bool = False,
        env: dict | None = None) -> subprocess.CompletedProcess:
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout,
                       env=env)
    if r.returncode != 0:
        raise Fail("command failed: %s\n%s\n%s" %
                   (" ".join(cmd), r.stdout[-4000:], r.stderr[-4000:]))
    if not quiet and (r.stdout.strip() or r.stderr.strip()):
        out("  " + (r.stdout + r.stderr).strip()[-1200:])
    return r


def require(path: str, hint: str = "") -> None:
    if not os.path.exists(path):
        raise Fail(f"missing {path}" + (f" ({hint})" if hint else ""))


def hostfs_put(image: str, src: str, dst: str) -> None:
    r = subprocess.run([HOSTFS, "--image", image, "--put", src, dst],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail(f"hostfs put {src} -> {dst}: {r.stdout}{r.stderr}")


def pick_gpu(mode: str = "auto") -> tuple[str, virgl_host.Caps]:
    try:
        gpu, caps = virgl_host.pick(mode)
    except RuntimeError as exc:
        raise Fail(str(exc))
    out(f"  GPU mode: {gpu} ({caps.summary()})")
    if gpu == "2d":
        out(f"  GPU fallback: {caps.reason or 'disabled'}")
    return gpu, caps


def new_session(disk: str, keep: bool, gpu: str):
    return w.Session(disk, virtio=True, keep=keep, disk_if="virtio",
                     gpu="gl" if gpu == "gl" else "2d")


def build_components(skip_packages: bool) -> None:
    os.makedirs(os.path.join(BUILD, "user"), exist_ok=True)
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    if not os.path.exists(NATIVE):
        out("  build native compositor")
        run([os.path.join(ROOT, "user/wayland/build.sh")], env=env)
    out("  build session launcher")
    run(["rustc", *RUST_FLAGS, os.path.join(ROOT, "user/programs/session.rs"),
         "-o", SESSION], env=env)
    if not os.path.exists(PKG):
        out("  build package manager")
        run(["rustc", *RUST_FLAGS, os.path.join(ROOT, "user/programs/pkg.rs"),
             "-o", PKG], env=env)
    if not os.path.exists(LAUNCH):
        run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
             os.path.join(ROOT, "tests/desktop/de_launch.c"), "-o", LAUNCH])
    if not os.path.exists(CLIENT):
        if not shutil.which("pkg-config"):
            raise Fail("pkg-config missing; install libgtk-3-dev")
        cflags = subprocess.run(["pkg-config", "--cflags", "gtk+-3.0"],
                                capture_output=True, text=True, check=True).stdout.split()
        libs = subprocess.run(["pkg-config", "--libs", "gtk+-3.0"],
                              capture_output=True, text=True, check=True).stdout.split()
        run(["gcc", "-O2", "-Wall", "-Wextra", *cflags,
             os.path.join(ROOT, "tests/desktop/de_session_client.c"),
             "-o", CLIENT, *libs])
    # Native-ABI Hyprland IPC probe, installed by the ferrum-hyprland package.
    # It is rebuilt unconditionally: it is small and a stale probe would make
    # the session-state assertions silently test the wrong protocol.
    out("  build native Hyprland IPC probe")
    run(["rustc", *RUST_FLAGS, os.path.join(ROOT, "user/programs/hyprprobe.rs"),
         "-o", os.path.join(BUILD, "hyprprobe")], env=env)
    # Layer-shell top bar.  Its protocol stubs come from the pinned Hyprland
    # source (the same wlr-layer-shell XML Hyprland generates its server side
    # from), so the client and server agree on the protocol generation.
    out("  build layer-shell bar")
    xml = os.environ.get(
        "FERRUM_LAYER_SHELL_XML",
        "/home/ubuntu/my_own_os/build/hyprland-src/Hyprland-0.42.0/"
        "protocols/wlr-layer-shell-unstable-v1.xml")
    if not os.path.exists(xml):
        raise Fail("missing " + xml + " (run tests/desktop/hyprland/build.sh)")
    scanner = shutil.which("wayland-scanner")
    if not scanner:
        raise Fail("wayland-scanner missing; install libwayland-dev")
    hdr = os.path.join(BUILD, "wlr-layer-shell-unstable-v1-client.h")
    proto = os.path.join(BUILD, "wlr-layer-shell-unstable-v1-protocol.c")
    run([scanner, "client-header", xml, hdr])
    run([scanner, "private-code", xml, proto])
    xdg = "/usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml"
    xdg_proto = os.path.join(BUILD, "xdg-shell-protocol.c")
    xdg_hdr = os.path.join(BUILD, "xdg-shell-client-protocol.h")
    if os.path.exists(xdg):
        if not os.path.exists(xdg_proto):
            run([scanner, "private-code", xdg, xdg_proto])
        if not os.path.exists(xdg_hdr):
            run([scanner, "client-header", xdg, xdg_hdr])
    wayland_cflags = subprocess.run(["pkg-config", "--cflags", "wayland-client"],
                                    capture_output=True, text=True,
                                    check=True).stdout.split()
    wayland_libs = subprocess.run(["pkg-config", "--libs", "wayland-client"],
                                  capture_output=True, text=True,
                                  check=True).stdout.split()
    bar_srcs = [os.path.join(ROOT, "tests/desktop/de_layer_bar.c"), proto]
    if os.path.exists(xdg_proto):
        bar_srcs.append(xdg_proto)
    run(["gcc", "-O2", "-Wall", "-Wextra", "-D_GNU_SOURCE",
         "-I" + BUILD, *wayland_cflags, *bar_srcs, "-o",
         os.path.join(BUILD, "de-layer-bar"), *wayland_libs])
    # In-tree Wayland terminal emulator: xdg-toplevel + wl_shm cell grid +
    # kernel PTY.  Built against the same xdg-shell stubs as the bar.
    out("  build terminal emulator")
    run(["gcc", "-O2", "-Wall", "-Wextra", "-D_GNU_SOURCE",
         "-I" + os.path.join(ROOT, "tests", "desktop"), "-I" + BUILD,
         os.path.join(ROOT, "tests/desktop/de_term.c"), xdg_proto,
         "-o", os.path.join(BUILD, "de-term"), *wayland_libs])
    # Session helper: starts the terminal and bar, then execs the GTK client.
    # Rebuilt unconditionally: a stale helper silently omits a client class
    # and the gate would then assert against the wrong session topology.
    run(["gcc", "-O2", "-Wall", "-Wextra", "-static", "-no-pie",
         os.path.join(ROOT, "tests/desktop/hypr_session.c"),
         "-o", os.path.join(BUILD, "hypr-session")])
    if not skip_packages:
        out("  build .fpkg packages (including Hyprland)")
        run([sys.executable, os.path.join(ROOT, "tests/desktop/de_packages.py"),
             "--hyprland", "--out", PACKAGES])


DE_INSTALLED_PREFIXES = (
    "ferrum-session-",
    "ferrum-de-runtime-",
    "ferrum-gtk-session-",
    "ferrum-hyprland-",
    "ferrum-hyprland-runtime-",
)


def package_owned_paths() -> set[str]:
    """Every /disk path the packages this gate installs will own.

    The Mesa closure overlaps libc/libm/libdrm/xcb and the EGL/GLES loaders.
    Staging one of those first would make the real `pkg install` refuse an
    untracked file, so only Mesa assets the installed packages do not own are
    staged into the image.

    The same repository can also contain `ferrum-gnome` and `ferrum-sway`.
    The GNOME package owns Mesa paths (including
    `/disk/lib/dri/virtio_gpu_dri.so`), but this gate never installs it.
    Counting every package in the directory used to filter the virgl driver
    out of the Hyprland image whenever a GNOME package happened to be built,
    which made `ferrum-session` correctly report `no-virtio-driver`.
    """
    owned: set[str] = set()
    if not os.path.isdir(PACKAGES):
        return owned
    for name in os.listdir(PACKAGES):
        if not name.endswith(".meta.json"):
            continue
        if not name.startswith(DE_INSTALLED_PREFIXES):
            continue
        try:
            with open(os.path.join(PACKAGES, name), encoding="utf-8") as f:
                meta = json.load(f)
        except (OSError, ValueError):
            continue
        for entry in meta.get("files", []):
            path = entry.get("path")
            if path:
                owned.add("/disk/" + path)
    return owned


def mesa_image_files() -> list[tuple[str, str]]:
    """Mesa runtime (virgl renderer plus the softpipe fallback) staged as a
    base-image asset.

    The v1 package format caps one entry at 8 MiB and a payload at 32 MiB;
    Mesa's libgallium is 42 MiB.  The Hyprland package and its own closure are
    installed from the repository; this shared Mesa runtime is staged into
    the DE image, like the `test-egl` gate does, and the gap is documented in
    docs/DESKTOP.md.  No package-install claim is made for libgallium.
    """
    import glob

    def one(pattern: str) -> str | None:
        hits = sorted(glob.glob(pattern))
        return hits[0] if hits else None

    pairs = {
        os.path.join(MESA, "src/egl/libEGL.so.1"): "/disk/lib/libEGL.so.1",
        os.path.join(MESA, "src/egl/libEGL_mesa.so.0"):
            "/disk/lib/libEGL_mesa.so.0",
        os.path.join(MESA, "src/gles/libGLESv2.so.2"):
            "/disk/lib/libGLESv2.so.2",
        os.path.join(MESA, "src/gbm/libgbm.so.1"): "/disk/lib/libgbm.so.1",
        os.path.join(MESA, "src/gallium/targets/dri/swrast_dri.so"):
            "/disk/lib/dri/swrast_dri.so",
        os.path.join(MESA, "src/gallium/targets/dri/kms_swrast_dri.so"):
            "/disk/lib/dri/kms_swrast_dri.so",
        os.path.join(MESA, "src/gallium/targets/dri/virtio_gpu_dri.so"):
            "/disk/lib/dri/virtio_gpu_dri.so",
        os.path.join(MESA, "src/gbm/backends/dri/dri_gbm.so"):
            "/disk/lib/gbm/dri_gbm.so",
        os.path.join(MESA, "src/gallium/targets/dri/libLLVM.so.20.1"):
            "/disk/lib/libLLVM.so.20.1",
        os.path.join(MESA, "share/glvnd/egl_vendor.d/50_mesa.json"):
            "/disk/share/glvnd/egl_vendor.d/50_mesa.json",
    }
    gallium = one(os.path.join(MESA, "src/gallium/targets/dri/libgallium-*.so"))
    if gallium:
        pairs[gallium] = "/disk/lib/" + os.path.basename(os.path.realpath(gallium))
    # Loaders and shared libraries owned by the repo packages must come from
    # `pkg install`, not from the staged image.
    runtime_owned = package_owned_paths() | {
        "/disk/lib/libEGL.so.1", "/disk/lib/libGLESv2.so.2",
        "/disk/lib/libGLdispatch.so.0", "/disk/lib/libgbm.so.1",
    }
    pairs = {src: dst for src, dst in pairs.items() if dst not in runtime_owned}
    missing = [src for src in pairs if not os.path.exists(src)]
    if missing:
        raise Fail("Mesa stage incomplete: " + ", ".join(missing) +
                   " (run tests/gpu/stage_mesa.py)")

    # Mesa's EGL/GBM loader is a dynamic closure too.  The DE runtime
    # packages already carry most of these; staging the full closure into the
    # image keeps this gate independent of package install order.
    env = dict(os.environ)
    env["LD_LIBRARY_PATH"] = ":".join([
        os.path.join(MESA, "src/egl"), os.path.join(MESA, "src/gles"),
        os.path.join(MESA, "src/gbm"),
        os.path.join(MESA, "src/gallium/targets/dri"),
        os.path.join(MESA, "src/gallium/targets/dril"),
        "/usr/lib/x86_64-linux-gnu", "/lib/x86_64-linux-gnu",
    ])
    seen = set(pairs.values())
    for src in list(pairs):
        r = subprocess.run(["ldd", src], capture_output=True, text=True, env=env)
        for line in r.stdout.splitlines():
            line = line.strip()
            if "=>" not in line:
                continue
            name, rest = line.split("=>", 1)
            dep = rest.strip().split(" (", 1)[0].strip()
            if name.strip() == "linux-vdso.so.1" or not dep or "not found" in rest:
                continue
            guest = "/disk/lib/" + name.strip()
            if guest in seen or guest in runtime_owned:
                continue
            pairs[os.path.realpath(dep)] = guest
            seen.add(guest)
    # hostfs paths are relative to the FFS2 root, which the guest mounts at
    # /disk.  Mesa's own files are addressed as /disk/... at runtime, but the
    # image write must use /lib/..., /share/... (a leading /disk would create
    # /disk/disk/... and make glvnd fail to load the vendor).
    def image_path(p: str) -> str:
        return p[len("/disk"):] if p.startswith("/disk/") else p

    return [(src, image_path(dst)) for src, dst in pairs.items()]


def fs_partition_lba(disk: str) -> tuple[int, int]:
    """Locate the type-0x99 FFS2 partition in the hybrid image's MBR."""
    with open(disk, "rb") as f:
        mbr = f.read(512)
    for i in range(4):
        e = mbr[446 + i * 16: 446 + (i + 1) * 16]
        if len(e) == 16 and e[4] == 0x99:
            return (int.from_bytes(e[8:12], "little"),
                    int.from_bytes(e[12:16], "little"))
    raise Fail("no type-0x99 FFS2 partition in " + disk)


def check_ffs2(disk: str, work: str) -> None:
    """Validate the on-disk FFS2 state after the package transactions.

    A QMP quit is not a clean unmount; the COW superblock ring must still
    leave a mountable generation.  Checking the raw partition with the host
    fsck catches a torn or corrupt commit before the reboot turns it into a
    confusing ENOENT from an unmounted /disk.
    """
    lba, sectors = fs_partition_lba(disk)
    raw = os.path.join(work, "post-install-ffs2.img")
    r = subprocess.run(["dd", "if=" + disk, "of=" + raw, "bs=512",
                        "skip=" + str(lba), "count=" + str(sectors),
                        "status=none"], capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("cannot extract the FFS2 partition: " + r.stderr)
    r = subprocess.run([HOSTFS, "--image", raw, "--check"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("FFS2 is corrupt after the package installs:\n" +
                   (r.stdout + r.stderr)[-4000:])
    out("  PASS post-install FFS2 check")


def stage_image(work: str, skip_packages: bool) -> str:
    require(FS_BASE, "run make first")
    require(KERNEL, "run make kernel first")
    require(STAGE1)
    require(STAGE2)
    require(HOSTFS, "run make hostfs")
    require(PKG)
    require(SESSION)
    fs = os.path.join(work, "hypr-ffs2.img")
    # Preserve FFS2 sparseness: the base image is 384 MiB apparent but only a
    # few MiB allocated, and the 512 MiB hybrid test image is built next to it.
    run(["cp", "--sparse=always", FS_BASE, fs], quiet=True)
    hostfs_put(fs, PKG, "/bin/pkg")
    out("  stage the Mesa runtime (virgl + softpipe fallback) into the image")
    mesa = mesa_image_files()
    for src, dst in mesa:
        hostfs_put(fs, src, dst)
    # A misplaced stage is invisible until Hyprland aborts in eglInitialize;
    # verify the two loader-critical paths are really in the FFS2 root.
    r = subprocess.run([HOSTFS, "--image", fs, "--ls", "/lib"],
                       capture_output=True, text=True)
    if r.returncode != 0:
        raise Fail("cannot list the staged FFS2 /lib: " + r.stderr)
    for name in ("libEGL_mesa.so.0", "libLLVM.so.20.1"):
        if name not in r.stdout:
            raise Fail("Mesa stage missing /lib/" + name +
                       " (hostfs paths are FFS2-root relative)")
    r = subprocess.run([HOSTFS, "--image", fs, "--ls", "/share/glvnd/egl_vendor.d"],
                       capture_output=True, text=True)
    if r.returncode != 0 or "50_mesa.json" not in r.stdout:
        raise Fail("Mesa stage missing /share/glvnd/egl_vendor.d/50_mesa.json")
    if not skip_packages:
        require(os.path.join(PACKAGES, "index.json"), "run de_packages.py --hyprland")
        # Stage only the Hyprland closure: build/packages also contains the
        # ~244 MiB GNOME package, which does not fit in this 384 MiB image
        # together with the Hyprland/GTK runtime and the staged Mesa driver.
        repo = os.path.join(work, "pkgrepo")
        de.stage_package_closure(repo, [
            "ferrum-session",
            "ferrum-de-runtime-1",
            "ferrum-de-runtime-2",
            "ferrum-gtk-session",
            "ferrum-hyprland",
        ])
        for name in sorted(os.listdir(repo)):
            if name.endswith((".fpkg", ".json")):
                hostfs_put(fs, os.path.join(repo, name),
                           "/var/lib/pkg/repo/" + name)
    disk = os.path.join(work, "hypr-disk.img")
    run([sys.executable, os.path.join(ROOT, "tools/mkdisk.py"),
         "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
         "--fs", fs, "--out", disk], quiet=True)
    return disk


def wait_prompt(s, timeout: float = 300) -> bytes:
    return s.serial.read_until(b"ferrum:/#", timeout)


def cmd(s, line: str, timeout: float = 300) -> bytes:
    s.serial.send(line)
    return wait_prompt(s, timeout)


def read_until_any(s, needles: list[bytes], timeout: float = 300) -> tuple[bytes, bytes | None]:
    """Read until one of `needles` appears, returning the matched needle.

    The Hyprland session can fail by exiting (SESSION-DONE on the serial)
    instead of reaching DE-SESSION-MAP-OK.  Waiting for the full 900 s in
    that case hides the crash report and makes each iteration needlessly
    long; this helper stops on either marker.
    """
    end = time.time() + timeout
    while time.time() < end:
        with s.serial.lock:
            for n in needles:
                idx = s.serial.buf.find(n)
                if idx >= 0:
                    out = s.serial.buf[: idx + len(n)]
                    s.serial.buf = s.serial.buf[idx + len(n):]
                    return out, n
        time.sleep(0.02)
    with s.serial.lock:
        out = s.serial.buf
        s.serial.buf = b""
    return out, None


def hyprland_log_text(s, transcript: bytes) -> str:
    """Return Hyprland's own log, which carries its GL_RENDERER line."""
    text = transcript.decode("utf-8", "replace")
    if "Renderer:" in text:
        return text
    m = re.search(rb"SESSION-START id=hyprland[^\n]* display=(/\S+)", transcript)
    if not m:
        return ""
    runtime = m.group(1).decode(errors="replace").rsplit("/", 1)[0]
    try:
        listing = cmd(s, f"run /bin/ls {runtime}/hypr", 120)
    except Exception:
        return ""
    sigs = re.findall(r"\b[0-9a-f]{40}_\d+_\d+\b", listing.decode(errors="replace"))
    for sig in sigs:
        try:
            r = cmd(s, f"run /bin/cat {runtime}/hypr/{sig}/hyprland.log", 180)
        except Exception:
            continue
        if b"Renderer:" in r:
            return r.decode("utf-8", "replace")
    return ""


def diagnose_guest(s, transcript: bytes) -> None:
    """Dump Hyprland's own crash/log files after the session has exited."""
    if b"SESSION-DONE" not in transcript:
        # A pixel/input failure leaves the session running; send the client's
        # quit key so the shell returns and the Hyprland log can be read.
        out("  (session still running; sending q for diagnostics)")
        try:
            s.qmp.key("q")
            end = time.time() + 90
            while time.time() < end:
                if b"SESSION-DONE" in s.serial.all:
                    break
                time.sleep(0.5)
        except Exception:
            pass
        transcript = bytes(s.serial.all)
        if b"SESSION-DONE" not in transcript:
            out("  (session did not exit; diagnostics unavailable)")
            return
    out("---- Hyprland diagnostics ----")
    # The session's exit leaves a shell prompt in front of the diagnostic
    # commands; consume it so each cat's output aligns with its command.
    try:
        wait_prompt(s, 30)
    except Exception:
        pass
    m = re.search(rb"crash report at (/\S+\.txt)", transcript)
    if m:
        path = m.group(1).decode()
        r = cmd(s, f"run /bin/cat {path}", 120)
        for line in r.decode(errors="replace").splitlines():
            out("  crash| " + line)
    m = re.search(rb"SESSION-START id=hyprland[^\n]* display=(/\S+)", transcript)
    if m:
        # display is <runtime>/wayland-1; Hyprland's state lives in <runtime>.
        runtime = m.group(1).decode().rsplit("/", 1)[0]
        sig_m = re.search(rb"Instance Signature: ([0-9A-Za-z_]+)", transcript)
        sigs = [sig_m.group(1).decode()] if sig_m else []
        if not sigs:
            r = cmd(s, f"run /bin/ls {runtime}/hypr", 60)
            out("  hyprdir| " + r.decode(errors="replace").replace("\n", " | ")[:800])
            sigs = re.findall(r"\b[0-9a-f]{40}_\d+_\d+\b", r.decode(errors="replace"))
        for sig in sigs:
            log = f"{runtime}/hypr/{sig}/hyprland.log"
            r = cmd(s, f"run /bin/cat {log}", 120)
            text = r.decode(errors="replace")
            if "No such file" in text or "ENOENT" in text:
                continue
            out(f"  hyprlog[{sig}]|")
            for line in text.splitlines()[-200:]:
                out("  log| " + line[:400])
            break


def expect(blob: bytes, needle: bytes, label: str) -> None:
    if needle not in blob:
        raise Fail(f"{label}: missing {needle!r}\n" +
                   blob.decode(errors="replace")[-8000:])


def colour_near(px, width: int, x: int, y: int, want: tuple[int, int, int],
                tol: int = 14) -> bool:
    r, g, b = w.pixel(px, width, x, y)
    return (abs(r - want[0]) <= tol and abs(g - want[1]) <= tol and
            abs(b - want[2]) <= tol)


def find_colour(px, width: int, height: int, want: tuple[int, int, int],
                tol: int = 20, step: int = 8):
    hits = []
    for y in range(step, height, step):
        for x in range(step, width, step):
            if colour_near(px, width, x, y, want, tol):
                hits.append((x, y))
                if len(hits) >= 32:
                    return hits
    return hits


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--skip-packages", action="store_true",
                    help="debug: use packages already installed in the image")
    ap.add_argument("--image", default=None,
                    help="debug: reuse a prepared disk image (implies --skip-packages)")
    ap.add_argument("--gpu", choices=("auto", "require", "off"), default="auto",
                    help="virtio-gpu-gl + virgl when the host supports it "
                         "(auto), require it, or force 2D + softpipe")
    args = ap.parse_args()
    open(LOG, "w").close()
    if not os.path.exists(FS_BASE):
        out("DE-HYPRLAND: SKIP (build/ffs2.img missing; run make first)")
        return 2
    out("== build session/compositor/package components")
    skip_packages = args.skip_packages or bool(args.image)
    build_components(skip_packages)
    work = tempfile.mkdtemp(prefix="ferrum-hypr-")
    s = None
    gpu, gpu_caps = pick_gpu(args.gpu)
    try:
        disk = args.image or stage_image(work, skip_packages)
        out(f"  work={work}")
        s = new_session(disk, args.keep, gpu)
        s.start()
        wait_prompt(s, 300)
        out("  booted FerrumOS")

        if not skip_packages:
            out("== remove base-image files the repo packages will own")
            # mkffs2 stages wayland-native and the stock session descriptors
            # without a package-database entry.  pkg refuses untracked files,
            # and --force is limited to local FILE installs, so the gate
            # clears exactly the paths owned by the packages it installs.
            for path in ("/disk/bin/wayland-native", "/disk/bin/session",
                         "/disk/bin/de-launch",
                         "/disk/usr/share/wayland-sessions/ferrum.desktop",
                         "/disk/bin/de-session-client",
                         "/disk/usr/share/wayland-sessions/ferrum-gtk.desktop"):
                cmd(s, f"run /bin/rm {path}", 60)
            out("== pkg repo add ferrum-de /disk/var/lib/pkg/repo")
            r = cmd(s, "run /disk/bin/pkg repo add ferrum-de /disk/var/lib/pkg/repo", 300)
            if b"pkg: repo added" not in r and b"pkg: repo updated" not in r:
                raise Fail("pkg repo add did not register the local repository:\n"
                           + r.decode(errors="replace")[-5000:])
            out("  PASS local .fpkg repository registered")
            out("== pkg install ferrum-session")
            r = cmd(s, "run /disk/bin/pkg install ferrum-session", 900)
            expect(r, b"pkg: installed ferrum-session", "ferrum-session install")
            out("  PASS ferrum-session installed from the repo")
            out("== pkg install ferrum-de-runtime-1")
            r = cmd(s, "run /disk/bin/pkg install ferrum-de-runtime-1", 2700)
            expect(r, b"pkg: installed ferrum-de-runtime-1", "runtime-1 install")
            out("== pkg install ferrum-de-runtime-2")
            r = cmd(s, "run /disk/bin/pkg install ferrum-de-runtime-2", 2700)
            expect(r, b"pkg: installed ferrum-de-runtime-2", "runtime-2 install")
            out("== pkg install ferrum-gtk-session")
            r = cmd(s, "run /disk/bin/pkg install ferrum-gtk-session", 1200)
            expect(r, b"pkg: installed ferrum-gtk-session", "gtk session install")
            out("  PASS GTK/session dependency chain installed")

            names = sorted(n for n in os.listdir(PACKAGES)
                           if n.startswith("ferrum-hyprland-runtime-")
                           and n.endswith(".fpkg"))
            if not names:
                raise Fail("no ferrum-hyprland-runtime-* packages were built")
            for name in names:
                pkg = name.rsplit("-0.", 1)[0]
                out(f"== pkg install {pkg}")
                r = cmd(s, f"run /disk/bin/pkg install {pkg}", 3600)
                expect(r, f"pkg: installed {pkg}".encode(), pkg + " install")
            out("  PASS Hyprland runtime closure installed from the repo")
            out("== pkg install ferrum-hyprland")
            r = cmd(s, "run /disk/bin/pkg install ferrum-hyprland", 1800)
            expect(r, b"pkg: installed ferrum-hyprland", "hyprland install")
            out("  PASS ferrum-hyprland installed from the repo")

            out("== validate the on-disk FFS2 state before rebooting")
            cmd(s, "umount /disk", 120)
            check_ffs2(disk, work)
            out("== reboot: packages must persist across a real boot")
            s.stop()
            s = new_session(disk, args.keep, gpu)
            s.start()
            wait_prompt(s, 300)
            out("  booted after reboot")
        else:
            out("== prepared image")

        out("== session list")
        r = cmd(s, "run /disk/bin/session list --all --verbose", 120)
        text = r.decode(errors="replace")
        if "SESSION id=hyprland" not in text:
            raise Fail("session list has no hyprland entry:\n" + text[-6000:])
        m = re.search(r"SESSION id=hyprland[^\n]*", text)
        line = m.group(0) if m else ""
        if "available=yes" not in line:
            raise Fail("hyprland session is not available=yes: " + line)
        out("  PASS session list: " + line)
        r = cmd(s, "run /disk/bin/session list --json", 120)
        m = re.search(rb"\[\{.*\}\]", r, re.S)
        if not m:
            raise Fail("session list --json did not emit a JSON array")
        arr = json.loads(m.group(0).decode())
        if not any(e["id"] == "hyprland" and e["available"] for e in arr):
            raise Fail("JSON session list has no available hyprland entry")
        out("  PASS session list --json lists an available hyprland session")
        if not skip_packages:
            out("  PASS installed hyprland session survived the reboot")

        out("== start the DM display compositor")
        # ferrum-session sets XDG_RUNTIME_DIR to this parent and builds
        # run-<pid> beneath it; the nested launcher's mkdir() is not recursive.
        cmd(s, "run /bin/mkdir /tmp/ferrum-dm-session", 60)
        fb = " --fb" if gpu == "gl" else ""
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-dm "
                      "--width 800 --height 600" + fb)
        r = s.serial.read_until(b"WAYLAND-READY", 240)
        expect(r, b"WAYLAND-READY", "native compositor")
        m = re.search(rb"spawn: pid (\d+)", r)
        comp_pid = int(m.group(1)) if m else None
        wait_prompt(s, 30)
        out("  PASS native wl_shm display ready")

        out("== ferrum-session --session hyprland (DM chooser path)")
        s.serial.send("run /disk/bin/ferrum-session --session hyprland "
                      "--socket /run/wayland-dm")
        r, marker = read_until_any(s, [b"DE-SESSION-MAP-OK", b"SESSION-DONE"], 900)
        text = r.decode(errors="replace")
        transcript = bytes(s.serial.all).decode("utf-8", "replace")
        if marker != b"DE-SESSION-MAP-OK":
            raise Fail("Hyprland session did not map a client (marker=%r):\n%s" %
                       (marker, transcript[-14000:]))
        for needle in ("FERRUM-SESSION-EXEC session=hyprland",
                       "SESSION-START id=hyprland",
                       "SESSION-COMPOSITOR-READY socket=/run/hypr/wayland-1",
                       "New aquamarine output with name WAYLAND-1",
                       "DE-SESSION-MAP-OK"):
            if needle not in transcript:
                raise Fail(f"Hyprland session missing {needle!r}:\n" +
                           transcript[-12000:])
        # The parent compositor prints WAYLAND-MAP on the first Hyprland
        # buffer commit.  The nested frame loop makes that parent stream very
        # chatty, and a serial chardev can drop lines under load; the QMP
        # pixel gate below is the authoritative mapped-output proof.  Keep
        # WAYLAND-MAP as corroborating evidence when it survives.
        if "WAYLAND-MAP" not in transcript:
            end = time.time() + 120
            while time.time() < end:
                transcript = bytes(s.serial.all).decode("utf-8", "replace")
                if "WAYLAND-MAP" in transcript:
                    break
                time.sleep(0.5)
        if "WAYLAND-MAP" in transcript:
            out("  PASS parent WAYLAND-MAP: " +
                next(line for line in transcript.splitlines() if "WAYLAND-MAP" in line))
        else:
            out("  (parent WAYLAND-MAP line not retained on the serial socket; "
                "QMP pixels are authoritative)")
        out("  PASS Hyprland compositor and GTK client mapped")
        out("  PASS Hyprland reported Aquamarine WAYLAND-1 output")

        # Renderer truth: the session launcher prints its selected mode, and
        # Hyprland's own log prints GL_RENDERER after EGL init.  A GPU boot
        # must show virgl; a 2D boot must show the softpipe fallback.
        if gpu == "gl":
            if "SESSION-GPU mode=virtio-gpu renderer=virgl" not in transcript:
                raise Fail("GPU boot did not select the virtio-gpu renderer:\n"
                           + transcript[-12000:])
            if "WAYLAND-FBSCANOUT" not in transcript:
                raise Fail("GPU boot did not present through the firmware "
                           "framebuffer; QMP capture would be unavailable:\n"
                           + transcript[-12000:])
            log_text = hyprland_log_text(s, bytes(s.serial.all))
            m = re.search(r"Renderer:\s*(\S+)", log_text)
            if not m:
                raise Fail("Hyprland log has no GL renderer line:\n"
                           + log_text[-8000:])
            if m.group(1) != "virgl":
                raise Fail(f"Hyprland renderer={m.group(1)}, want virgl:\n"
                           + log_text[-8000:])
            out(f"  PASS Hyprland GL renderer: {m.group(1)} "
                "(EGL/GBM on the virtio-gpu render node, FBO readback to wl_shm)")
        else:
            if "SESSION-GPU mode=softpipe" not in transcript:
                raise Fail("2D boot has no softpipe fallback marker:\n"
                           + transcript[-12000:])
            log_text = hyprland_log_text(s, bytes(s.serial.all))
            m = re.search(r"Renderer:\s*(\S+)", log_text)
            if m and m.group(1) not in ("softpipe", "llvmpipe", "swrast"):
                raise Fail(f"2D boot Hyprland renderer={m.group(1)}")
            out(f"  PASS Hyprland 2D fallback renderer: "
                f"{m.group(1) if m else 'softpipe'}")

        # The QMP cursor starts at (0,0); sample the top-right background
        # instead, outside both Hyprland's client window and the cursor.
        shot = os.path.join(work, "hypr-before.ppm")
        first = None
        for attempt in range(45):
            s.qmp.screendump(shot)
            width, height, px = w.read_ppm(shot)
            green = find_colour(px, width, height, (46, 125, 51))
            blue = find_colour(px, width, height, (20, 102, 191))
            # Hyprland's own 0xff203040 background is distinct from the
            # native parent's (32,40,48)/(24,32,40) desktop checkerboard.
            bg = find_colour(px, width, height, (32, 48, 64), tol=10, step=16)
            if green and blue and len(bg) >= 4:
                first = (width, height, len(green), len(blue), len(bg))
                break
            time.sleep(0.7)
        if first is None:
            raise Fail("QMP never showed Hyprland background + GTK green/blue content")
        out(f"  PASS QMP pixels before toggle: {first[0]}x{first[1]}, "
            f"background+green/blue client content ({first[4]} background samples)")

        out("== input through Hyprland to the GTK client")
        r_all = b""
        for _ in range(5):
            s.qmp.abs(400 * 32767 // 799, 320 * 32767 // 599)
            time.sleep(0.5)
            s.qmp.button(True)
            s.qmp.button(False)
            time.sleep(1.0)
            r_all += s.serial.read_until(b"DE-SESSION-BUTTON button=1", 20)
            if b"DE-SESSION-BUTTON button=1" in r_all:
                break
        for _ in range(6):
            s.qmp.key("a")
            r_all += s.serial.read_until(b"DE-SESSION-KEY keyval=97", 60)
            if b"DE-SESSION-KEY keyval=97" in r_all:
                break
            time.sleep(0.5)
        expect(r_all, b"DE-SESSION-KEY keyval=97", "keyboard event to GTK")
        expect(r_all, b"DE-SESSION-BUTTON button=1", "pointer button to GTK")
        out("  PASS pointer button and keyboard reach the GTK client")

        s.qmp.key("c")
        r = s.serial.read_until(b"DE-SESSION-DRAW-OK", 240)
        r += s.serial.read_until(b"\n", 30)
        expect(r, b"state=1", "GTK state toggle")
        out("  PASS 'c' toggled the GTK session state")

        shot2 = os.path.join(work, "hypr.ppm")
        red = yellow = None
        last = None
        for attempt in range(45):
            s.qmp.screendump(shot2)
            width, height, px = w.read_ppm(shot2)
            red = find_colour(px, width, height, (204, 46, 46))
            yellow = find_colour(px, width, height, (230, 191, 25))
            bg = find_colour(px, width, height, (32, 48, 64), tol=10, step=16)
            if red and yellow and len(bg) >= 4:
                break
            last = (len(red or []), len(yellow or []), len(bg))
            time.sleep(0.7)
        else:
            raise Fail(f"QMP pixels never showed the red/yellow client state: {last}")
        rx, ry = red[0]
        yx, yy = yellow[0]
        out(f"  PASS QMP pixels: {width}x{height}, Hyprland background "
            f"({len(bg)} samples), red at ({rx},{ry}), yellow at ({yx},{yy})")
        # Keep the captured frame next to the log for inspection.
        try:
            shutil.copyfile(shot2, os.path.join(BUILD, "de-hyprland.ppm"))
        except OSError:
            pass

        s.qmp.key("q")
        r = s.serial.read_until(b"SESSION-DONE", 240)
        expect(r, b"SESSION-CLIENT-EXIT pid=", "client exit")
        expect(r, b"status=0", "client exit status")
        wait_prompt(s, 180)
        out("  PASS Hyprland session exited cleanly after 'q'")

        if comp_pid is not None:
            try:
                s.serial.send(f"kill {comp_pid}")
                wait_prompt(s, 30)
            except Exception:
                pass
        out("DE-HYPRLAND: PASS")
        return 0
    except Fail as e:
        out(f"DE-HYPRLAND: FAIL: {e}")
        if s is not None:
            try:
                diagnose_guest(s, bytes(s.serial.all))
            except Exception as de:
                out(f"  (diagnostics failed: {de})")
            try:
                tail = bytes(s.serial.all).decode("utf-8", "replace")
                out("---- serial tail ----")
                out(tail[-20000:])
            except Exception:
                pass
        return 1
    finally:
        if s is not None:
            s.stop()
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
