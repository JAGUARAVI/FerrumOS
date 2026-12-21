#!/usr/bin/env python3
"""FerrumOS native Settings GUI gate (BIOS, q35, virtio-gpu/tablet, QMP).

Boots a disposable copy of `build/ferrum-bios.img`, starts the native
`/disk/bin/wayland-native` compositor and `/disk/bin/ferrum-desktop` shell,
and drives the shell-owned **Settings** window.  No GTK, Qt, WebKit, Linux
ABI, D-Bus settings daemon or authentication stack is involved.

The test proves, with serial `DESKTOP-*` markers and QMP pixels/input:

  1. Settings opens from `Super+,` and from the launcher grid tile, with a
     real 660x480 xdg toplevel titled "Settings" and System/Network/
     Appearance/About panes;
  2. bounded text editing (click field, Ctrl+U, type, Apply) and a hostname
     change that applies through `SYS_HOSTNAME` before the store write;
  3. an invalid hostname is rejected without a store change;
  4. Network DHCP -> static and static -> DHCP Apply through `SYS_NETCTL`,
     with the valid static fields retained in the store;
  5. an invalid IPv4 address is rejected without a store change;
  6. Revert reloads the store and re-applies it to the live runtime;
  7. Appearance applies the alternate Ember palette immediately to a known
     top-bar pixel (and persists `theme=ember`);
  8. the About pane states the release, native ABI and the explicit
     non-security-boundary text;
  9. Esc closes the window cleanly, the launcher reopens it, and Meta+Q
     exits the desktop 0; shell commands then read the store/runtime back.

QEMU is the test machine.  This is not a physical-hardware, GNOME/KDE,
authentication/PAM, user-separation or settings-daemon claim.

Usage: tests/desktop/settings_gui_test.py [--keep]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.join(ROOT, "tests", "desktop"))
import desktop_test as d  # noqa: E402

w = d.w
BUILD = d.BUILD
PROMPT = b"ferrum:/# "

# Palette contract shared with user/desktop/theme.rs.
SURFACE0 = (0x16, 0x1B, 0x28)
SURFACE2 = (0x26, 0x2E, 0x42)
TITLE_ON = (0x1D, 0x24, 0x36)
WINDOW = (0x11, 0x15, 0x1F)
ACCENT = (0x8A, 0xA9, 0xFF)
ALT_SURFACE0 = (0x24, 0x1B, 0x17)
ALT_ACCENT = (0xFF, 0xB7, 0x87)


def fail(msg: str) -> None:
    raise w.Fail(msg)


class NetSession(w.Session):
    """Desktop Session plus an e1000 NIC on QEMU user-net.

    This gate supplies its own `-netdev`/`-device` pair (rather than the
    shared Session NIC) so it can prove the exact QEMU user-net topology the
    Settings DHCP/static Apply path edits.  Everything else (q35,
    virtio-gpu, virtio-tablet, QMP, serial) matches the shared harness.
    """

    def start(self):
        cmd = [
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1536",
            "-smp", "1", "-display", "none", "-no-reboot",
            "-serial", f"unix:{self.serial_path},server=on,wait=on",
            "-monitor", f"unix:{self.monitor_path},server=on,wait=off",
            "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
            "-netdev", "user,id=n0", "-device", "e1000,netdev=n0",
            "-device", "virtio-tablet-pci",
            "-drive", f"file={self.image},format=raw,if=ide",
            "-vga", "none", "-device", "virtio-gpu-pci",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                     stderr=subprocess.DEVNULL)
        self.serial = w.Serial(w.connect_unix(self.serial_path, 300))
        self.monitor = w.Monitor(w.connect_unix(self.monitor_path, 300))
        self.qmp = w.QMP(w.connect_unix(self.qmp_path, 300))
        self._pick_tablet()


def run_cmd(s, cmd: str, timeout: float = 120.0) -> str:
    # Discard any prompt/newline bytes left in the unconsumed serial suffix;
    # matching one of those would make this command look like an empty reply.
    d.drain(s, 0.6)
    start = len(s.serial.all)
    s.serial.send(cmd)
    out = s.serial.read_until(PROMPT, timeout)
    if PROMPT not in out:
        fail(f"timeout running {cmd!r}; tail={bytes(s.serial.all)[start:][-2000:]!r}")
    return bytes(s.serial.all)[start:].decode("utf-8", "replace")


def clear_shell_line(s) -> None:
    """Discard keystrokes queued while the desktop owned the console.

    `SYS_GUI(true)` gates the shell's input read but the serial/keyboard ring
    still stores the bytes; when the desktop exits, the shell drains them into
    its line editor.  Ctrl+C + Enter clears that line before commands.
    """
    time.sleep(1.0)
    start = len(s.serial.all)
    s.serial.send("\x03")
    time.sleep(0.4)
    s.serial.send("")
    d.expect(s, PROMPT, start, 30)


def marker_re(s, pattern: bytes):
    return list(re.finditer(pattern, bytes(s.serial.all)))


def count_marker(s, pattern: bytes) -> int:
    return len(marker_re(s, pattern))


def last_rect(s, tab: str, name: str, timeout: float = 20.0):
    """Latest logged rect for `tab/name`, waiting for the render that logs it.

    The click marker is printed before `SettingsApp::render` runs
    `log_geometry`, and a periodic repaint can satisfy a `wait_commit` that
    started before the tab switch, so a single read can miss the new tab's
    rects.  Poll instead; a real regression still times out.
    """
    pat = (rb"DESKTOP-SETTINGS-RECT tab=%s name=%s "
           rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)"
           % (tab.encode(), name.encode()))
    end = time.time() + timeout
    while True:
        ms = marker_re(s, pat)
        if ms:
            return tuple(int(v) for v in ms[-1].groups())
        if time.time() > end:
            fail(f"no Settings rect {tab}/{name}; "
                 f"tail={bytes(s.serial.all)[-1800:]!r}")
        d.sleep(0.2)


def click_rect(s, win, r, out_w: int, out_h: int, fx=0.5, fy=0.5):
    x = win[0] + r[0] + int(r[2] * fx)
    y = win[1] + r[1] + int(r[3] * fy)
    d.click(s, x, y, out_w, out_h)


def click_marker(s, win, r, out_w: int, out_h: int, marker: bytes,
                 timeout: float = 20.0, attempts: int = 3, fx=0.5, fy=0.5):
    """Click a Settings element and require its real shell marker.

    The evdev/tablet queue can drop an absolute move or button under TCG; a
    retry is still validated by the marker the click must produce.
    """
    start = len(s.serial.all)
    for _ in range(attempts):
        click_rect(s, win, r, out_w, out_h, fx, fy)
        end = time.time() + timeout
        while time.time() < end:
            if marker in bytes(s.serial.all)[start:]:
                return
            d.drain(s, 0.2)
    d.expect(s, marker, start, 0.5)


def sample(s, win, r, fx: float, fy: float):
    return (win[0] + r[0] + int(r[2] * fx),
            win[1] + r[1] + int(r[3] * fy))


def check_px(s, name: str, win, r, fx: float, fy: float, color, label,
             tol: int = 0, timeout: float = 20.0):
    """Require `color` at the sampled point, polling while the UI catches up.

    The guest may still be presenting an earlier frame when the assertion
    runs (the compositor logs a commit before the pixels reach the scanout),
    so a single screendump can read the previous tab.  The assertion is
    unchanged: a real regression never matches and fails after `timeout`.
    """
    x, y = sample(s, win, r, fx, fy)
    end = time.time() + timeout
    while True:
        sw, sh, px = d.shot(s, name)
        rr, gg, bb = d.pixel(px, sw, x, y)
        if (abs(rr - color[0]) <= tol and abs(gg - color[1]) <= tol
                and abs(bb - color[2]) <= tol):
            return
        if time.time() > end:
            fail(f"{label} at ({x},{y}) is ({rr},{gg},{bb}), want {color}")
        d.sleep(0.2)


def check_abs(s, name: str, x: int, y: int, color, label, tol: int = 0,
              timeout: float = 20.0):
    end = time.time() + timeout
    while True:
        sw, sh, px = d.shot(s, name)
        rr, gg, bb = d.pixel(px, sw, x, y)
        if (abs(rr - color[0]) <= tol and abs(gg - color[1]) <= tol
                and abs(bb - color[2]) <= tol):
            return
        if time.time() > end:
            fail(f"{label} at ({x},{y}) is ({rr},{gg},{bb}), want {color}")
        d.sleep(0.2)


def ctrl_u(s) -> None:
    d.combo(s, ["ctrl"], "u")


def press(s, qcode: str) -> None:
    d.key_down(s, qcode)
    time.sleep(0.08)
    d.key_up(s, qcode)
    time.sleep(0.2)


def open_settings_by_shortcut(s, transcript) -> tuple[int, int, int, int, int]:
    start = len(s.serial.all)
    d.combo(s, ["meta_l"], "comma")
    d.expect(s, b"DESKTOP-SHORTCUT key=meta-comma action=settings", start, 60)
    d.expect(s, b"DESKTOP-LAUNCH name=settings", start, 60)
    d.expect(s, b"DESKTOP-SETTINGS open=1", start, 60)
    win = d.wait_rect(s, "Settings", 20)
    d.expect(s, b"DESKTOP-FOCUS name=settings", start, 60)
    d.expect(s, b"DESKTOP-FOCUS-FLUSH name=settings", start, 60)
    d.wait_commit(s, win[4], start, 30)
    transcript.append(bytes(s.serial.all)[start:])
    return win


def run_gui(disk: str, transcript: list[bytes], keep: bool = False) -> None:
    s = NetSession(disk, virtio=True, keep=keep)
    try:
        s.start()
        boot = s.serial.read_until(PROMPT, 180)
        transcript.append(boot)
        if b"FerrumOS" not in boot:
            fail("kernel did not boot")

        spawn_start = len(s.serial.all)
        s.serial.send("spawn /disk/bin/wayland-native --socket /run/wayland-0")
        d.expect(s, b"WAYLAND-READY", spawn_start, 180)
        d.expect(s, PROMPT, spawn_start, 60)
        if b"WAYLAND-DRM card0" not in bytes(s.serial.all)[spawn_start:]:
            fail("compositor did not initialise DRM")
        m = re.search(rb"mode=(\d+)x(\d+)", bytes(s.serial.all)[spawn_start:])
        if not m:
            fail("no compositor output mode")
        out_w, out_h = int(m.group(1)), int(m.group(2))
        if out_w < 640 or out_h < 480:
            fail(f"output {out_w}x{out_h} too small")

        run_start = len(s.serial.all)
        s.serial.send("run /disk/bin/ferrum-desktop --socket /run/wayland-0")
        d.expect(s, b"DESKTOP-READY", run_start, 180)
        d.expect(s, b"DESKTOP-FOCUS-FLUSH name=clock", run_start, 30)
        ready = bytes(s.serial.all)[run_start:]
        transcript.append(ready)
        if b"DESKTOP-FAIL" in ready:
            fail("desktop reported failure: " + repr(ready[-1500:]))
        if b"DESKTOP-THEME name=ferrum-nocturne" not in ready:
            fail("default Nocturne palette missing before Settings")
        print(f"  compositor {out_w}x{out_h}; desktop ready, Nocturne palette")

        # ---- 1. shortcut open, title, panes, pixels --------------------
        win = open_settings_by_shortcut(s, transcript)
        sx, sy, swin, shin, ssid = win
        if swin < 600 or shin < 450:
            fail(f"Settings window unexpectedly small: {swin}x{shin}")
        open_line = marker_re(s, rb"DESKTOP-SETTINGS open=1[^\n]*")[-1].group(0)
        if b'hostname="ferrum"' not in open_line or b"mode=dhcp" not in open_line:
            fail("Settings open state does not match defaults: " + repr(open_line))
        if b'store=defaults' not in open_line:
            fail("first boot store should be defaults: " + repr(open_line))
        if b"present=1 link=1 ip=10.0.2.15 source=dhcp" not in open_line:
            fail("Settings did not read live link/IP/source: " + repr(open_line))
        print(f"  Settings window {swin}x{shin} at {sx},{sy}")

        # All four panes are real interactive tab rects.
        for tab in ("system", "network", "appearance", "about"):
            last_rect(s, "system", "tab-" + tab)
        tab_system = last_rect(s, "system", "tab-system")
        field_host = last_rect(s, "system", "field-hostname")
        btn_apply = last_rect(s, "system", "btn-apply")
        check_px(s, "settings-system", win, tab_system, 0.9, 0.8, SURFACE2,
                 "active System tab")
        check_px(s, "settings-system", win, field_host, 0.9, 0.8, SURFACE0,
                 "hostname field")
        check_px(s, "settings-system", win, btn_apply, 0.04, 0.3, ACCENT,
                 "Apply button")
        check_abs(s, "settings-system", sx + 30, sy + 260, SURFACE0,
                  "left pane body")
        check_abs(s, "settings-system", sx + 420, sy + 330, WINDOW,
                  "right pane body")
        check_abs(s, "settings-system", sx + 120, sy + 16, TITLE_ON,
                  "focused Settings titlebar")
        print("  PASS title/panes/fields/buttons via serial rects + QMP pixels")

        # ---- 2. hostname edit + Apply (runtime before store) -----------
        apply_start = len(s.serial.all)
        click_marker(s, win, field_host, out_w, out_h,
                     b"DESKTOP-SETTINGS-FOCUS tab=system item=field-hostname")
        ctrl_u(s)
        d.type_text(s, "fern-gui")
        click_marker(s, win, btn_apply, out_w, out_h,
                     b'DESKTOP-SETTINGS-APPLY kind=hostname value="fern-gui"',
                     timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-APPLY kind=hostname value="fern-gui" '
                    b'runtime=ok store=ok', apply_start, 60)
        d.expect(s, b'live_hostname="fern-gui"', apply_start, 30)
        transcript.append(bytes(s.serial.all)[apply_start:])
        print("  PASS hostname fern-gui applied via SYS_HOSTNAME then stored")

        # ---- 3. invalid hostname rejected, no store write --------------
        reject_start = len(s.serial.all)
        applies_before = count_marker(s, rb"DESKTOP-SETTINGS-APPLY kind=hostname[^\n]*")
        click_marker(s, win, field_host, out_w, out_h,
                     b"DESKTOP-SETTINGS-FOCUS tab=system item=field-hostname", fx=0.2)
        ctrl_u(s)
        d.type_text(s, "bad name")
        click_marker(s, win, btn_apply, out_w, out_h,
                     b'DESKTOP-SETTINGS-REJECT kind=hostname reason=invalid '
                     b'value="bad name" store=unchanged', timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-REJECT kind=hostname reason=invalid '
                    b'value="bad name" store=unchanged', reject_start, 60)
        applies_after = count_marker(s, rb"DESKTOP-SETTINGS-APPLY kind=hostname[^\n]*")
        if applies_after != applies_before:
            fail("invalid hostname reached the runtime/store apply path")
        transcript.append(bytes(s.serial.all)[reject_start:])
        print("  PASS invalid hostname rejected with store=unchanged")

        # ---- 4. Network: static apply, invalid reject, Revert ----------
        net_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "system", "tab-network"), out_w, out_h,
                     b"DESKTOP-SETTINGS-TAB tab=network")
        d.expect(s, b"DESKTOP-SETTINGS-TAB tab=network", net_start, 30)
        d.wait_commit(s, ssid, net_start, 30)
        tab_network = last_rect(s, "network", "tab-network")
        tab_system_n = last_rect(s, "network", "tab-system")
        check_px(s, "settings-network", win, tab_network, 0.9, 0.8, SURFACE2,
                 "active Network tab")
        check_px(s, "settings-network", win, tab_system_n, 0.9, 0.8, SURFACE0,
                 "inactive System tab")

        click_marker(s, win, last_rect(s, "network", "mode-static"), out_w, out_h,
                     b"DESKTOP-SETTINGS-MODE mode=static applied=0")
        d.expect(s, b"DESKTOP-SETTINGS-MODE mode=static applied=0", net_start, 30)
        for name, value in (("field-ip", "10.0.2.40"),
                            ("field-prefix", "24"),
                            ("field-gw", "10.0.2.2"),
                            ("field-dns", "10.0.2.3")):
            focus_item = b"DESKTOP-SETTINGS-FOCUS tab=network item=" + name.encode()
            click_marker(s, win, last_rect(s, "network", name), out_w, out_h,
                         focus_item, fx=0.2)
            ctrl_u(s)
            d.type_text(s, value)
        static_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "network", "btn-apply"), out_w, out_h,
                     b"DESKTOP-SETTINGS-APPLY kind=network mode=static",
                     timeout=90)
        d.expect(s, b"DESKTOP-SETTINGS-APPLY kind=network mode=static", static_start, 90)
        d.expect(s, b"runtime=ok store=ok", static_start, 90)
        d.expect(s, b"live_ip=10.0.2.40", static_start, 30)
        d.expect(s, b"source=static", static_start, 30)
        transcript.append(bytes(s.serial.all)[net_start:])
        print("  PASS DHCP -> static 10.0.2.40/24 applied and stored")

        bad_start = len(s.serial.all)
        net_applies = count_marker(s, rb"DESKTOP-SETTINGS-APPLY kind=network[^\n]*")
        click_marker(s, win, last_rect(s, "network", "field-ip"), out_w, out_h,
                     b"DESKTOP-SETTINGS-FOCUS tab=network item=field-ip", fx=0.2)
        ctrl_u(s)
        d.type_text(s, "999.1.2.3")
        click_marker(s, win, last_rect(s, "network", "btn-apply"), out_w, out_h,
                     b'DESKTOP-SETTINGS-REJECT kind=net.ip reason="invalid IPv4 address" '
                     b'value="999.1.2.3" store=unchanged', timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-REJECT kind=net.ip reason="invalid IPv4 address" '
                    b'value="999.1.2.3" store=unchanged', bad_start, 60)
        if count_marker(s, rb"DESKTOP-SETTINGS-APPLY kind=network[^\n]*") != net_applies:
            fail("invalid IPv4 reached netctl/store apply")
        transcript.append(bytes(s.serial.all)[bad_start:])
        print("  PASS invalid IPv4 rejected with store=unchanged")

        # Restore a valid address, then prove Revert reloads the stored
        # static mode and re-applies it after a form-only DHCP click.
        click_marker(s, win, last_rect(s, "network", "field-ip"), out_w, out_h,
                     b"DESKTOP-SETTINGS-FOCUS tab=network item=field-ip", fx=0.2)
        ctrl_u(s)
        d.type_text(s, "10.0.2.40")
        click_marker(s, win, last_rect(s, "network", "mode-dhcp"), out_w, out_h,
                     b"DESKTOP-SETTINGS-MODE mode=dhcp applied=0")
        d.expect(s, b"DESKTOP-SETTINGS-MODE mode=dhcp applied=0", bad_start, 30)
        rev_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "network", "btn-revert"), out_w, out_h,
                     b"DESKTOP-SETTINGS-REVERT tab=network store=loaded runtime=ok",
                     timeout=90)
        d.expect(s, b"DESKTOP-SETTINGS-REVERT tab=network store=loaded runtime=ok",
                 rev_start, 90)
        d.expect(s, b"mode=static", rev_start, 30)
        d.expect(s, b"source=static", rev_start, 30)
        transcript.append(bytes(s.serial.all)[rev_start:])
        print("  PASS Revert restored the stored static mode and re-applied it")

        dhcp_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "network", "mode-dhcp"), out_w, out_h,
                     b"DESKTOP-SETTINGS-MODE mode=dhcp applied=0")
        click_marker(s, win, last_rect(s, "network", "btn-apply"), out_w, out_h,
                     b"DESKTOP-SETTINGS-APPLY kind=network mode=dhcp", timeout=90)
        d.expect(s, b"DESKTOP-SETTINGS-APPLY kind=network mode=dhcp", dhcp_start, 90)
        d.expect(s, b"runtime=ok store=ok", dhcp_start, 90)
        d.expect(s, b"source=dhcp", dhcp_start, 90)
        transcript.append(bytes(s.serial.all)[dhcp_start:])
        print("  PASS static -> DHCP applied and stored")

        # ---- 5. Appearance: alternate palette immediately --------------
        app_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "network", "tab-appearance"), out_w, out_h,
                     b"DESKTOP-SETTINGS-TAB tab=appearance")
        d.expect(s, b"DESKTOP-SETTINGS-TAB tab=appearance", app_start, 30)
        d.wait_commit(s, ssid, app_start, 30)
        bar = d.rect(s, rb"DESKTOP-BAR x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "bar")
        sw, sh, px = d.shot(s, "settings-appearance")
        before = d.pixel(px, sw, bar[0] + 20, bar[1] + bar[3] - 3)
        if before != SURFACE0:
            fail(f"top bar before palette change is {before}, want {SURFACE0}")
        theme_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "appearance", "theme-ember"), out_w, out_h,
                     b'DESKTOP-SETTINGS-APPLY kind=theme value="ember"', timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-APPLY kind=theme value="ember" '
                    b'palette=ferrum-ember runtime=ok store=ok', theme_start, 60)
        d.expect(s, b"DESKTOP-THEME-APPLY name=ferrum-ember", theme_start, 60)
        d.wait_commit_dims(s, out_w, d.PANEL_H, theme_start, 30)
        d.sleep(0.4)
        sw, sh, px = d.shot(s, "settings-ember")
        after = d.pixel(px, sw, bar[0] + 20, bar[1] + bar[3] - 3)
        if after != ALT_SURFACE0:
            fail(f"Ember top bar is {after}, want {ALT_SURFACE0}")
        ember_card = last_rect(s, "appearance", "theme-ember")
        check_abs(s, "settings-ember",
                  sx + ember_card[0] + 2, sy + ember_card[1] + ember_card[3] // 2,
                  ALT_ACCENT, "selected Ember card bar")
        transcript.append(bytes(s.serial.all)[app_start:])
        print(f"  PASS Ember palette live: top bar {before} -> {after} (QMP pixels)")

        # ---- 5b. Tiling toggle persists desktop.tiling -----------------
        # The toggle is a real settings write, not a visual: the compositor is
        # a separate process, so the only way the choice survives is the store.
        tile_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "appearance", "toggle-tiling"), out_w,
                     out_h, b"DESKTOP-SETTINGS-APPLY kind=tiling", timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-APPLY kind=tiling value="on" '
                    b"runtime=na store=ok", tile_start, 60)
        print("  PASS Tiling toggle saved desktop.tiling=on")
        tile2 = len(s.serial.all)
        click_marker(s, win, last_rect(s, "appearance", "toggle-tiling"), out_w,
                     out_h, b'DESKTOP-SETTINGS-APPLY kind=tiling value="off"',
                     timeout=60)
        d.expect(s, b'DESKTOP-SETTINGS-APPLY kind=tiling value="off" '
                    b"runtime=na store=ok", tile2, 60)
        print("  PASS Tiling toggle saved desktop.tiling=off")

        # ---- 6. About pane and Esc close -------------------------------
        about_start = len(s.serial.all)
        click_marker(s, win, last_rect(s, "appearance", "tab-about"), out_w, out_h,
                     b"DESKTOP-SETTINGS-TAB tab=about")
        d.expect(s, b"DESKTOP-SETTINGS-TAB tab=about", about_start, 30)
        d.expect(s, b"DESKTOP-SETTINGS-ABOUT name=FerrumOS version=0.1.4 "
                    b"abi=native security=root-not-a-boundary", about_start, 30)
        d.wait_commit(s, ssid, about_start, 30)
        sw, sh, px = d.shot(s, "settings-about")
        d.check_dark(px, sw, sh, sx + 30, sy + 260, "About pane body is drawn")
        transcript.append(bytes(s.serial.all)[about_start:])
        print("  PASS About pane with version/ABI/root-not-a-boundary marker")

        close_start = len(s.serial.all)
        press(s, "esc")
        d.expect(s, b"DESKTOP-CLOSE name=settings", close_start, 30)
        d.sleep(0.5)
        sw, sh, px = d.shot(s, "settings-closed")
        rr, gg, bb = d.pixel(px, sw, sx + 420, sy + 330)
        if (rr, gg, bb) == WINDOW:
            fail("Settings body still visible after Esc")
        transcript.append(bytes(s.serial.all)[close_start:])
        print("  PASS Esc closes Settings cleanly")

        # ---- 7. launcher tile opens Settings again ---------------------
        launcher = d.rect(s, rb"DESKTOP-LAUNCHER x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)",
                          "launcher")
        menu_start = len(s.serial.all)
        d.click(s, launcher[0] + launcher[2] // 2, launcher[1] + launcher[3] // 2,
                out_w, out_h)
        d.expect(s, b"DESKTOP-MENU open=1", menu_start, 60)
        # `rect()` reads the serial once; the per-tile records are emitted
        # right after the `open=1` line, so wait for the tile explicitly.
        d.expect(s, b"DESKTOP-MENU-ITEM name=settings", menu_start, 60)
        item = d.rect(s, rb"DESKTOP-MENU-ITEM name=settings "
                          rb"x=(-?\d+) y=(-?\d+) w=(\d+) h=(\d+)", "settings tile")
        d.click(s, item[0] + item[2] // 2, item[1] + item[3] // 2, out_w, out_h)
        d.expect(s, b"DESKTOP-MENU-CLICK item=settings", menu_start, 60)
        d.expect(s, b"DESKTOP-LAUNCH name=settings", menu_start, 60)
        d.expect(s, b"DESKTOP-SETTINGS open=1", menu_start, 60)
        win2 = d.wait_rect(s, "Settings", 20)
        transcript.append(bytes(s.serial.all)[menu_start:])
        print("  PASS launcher tile reopened the Settings toplevel")

        # Keyboard focus ring: Tab moves to the Network tab, Enter opens it,
        # Shift+Tab moves focus back to the System tab without switching.
        kb_start = len(s.serial.all)
        press(s, "tab")
        d.expect(s, b"DESKTOP-SETTINGS-FOCUS tab=system item=tab-network", kb_start, 30)
        press(s, "ret")
        d.expect(s, b"DESKTOP-SETTINGS-TAB tab=network", kb_start, 30)
        d.combo(s, ["shift"], "tab")
        d.expect(s, b"DESKTOP-SETTINGS-FOCUS tab=network item=tab-system", kb_start, 30)
        transcript.append(bytes(s.serial.all)[kb_start:])
        print("  PASS Tab/Enter/Shift+Tab drive the Settings focus ring")

        # ---- 8. Meta+W close, Meta+Q quit ------------------------------
        quit_start = len(s.serial.all)
        d.combo(s, ["meta_l"], "w")
        d.expect(s, b"DESKTOP-SHORTCUT key=meta-w action=close", quit_start, 30)
        d.expect(s, b"DESKTOP-CLOSE name=settings", quit_start, 30)
        d.combo(s, ["meta_l"], "q")
        d.expect(s, b"DESKTOP-SHORTCUT key=meta-q action=quit", quit_start, 60)
        d.expect(s, b"DESKTOP-QUIT", quit_start, 60)
        d.expect(s, PROMPT, quit_start, 30)
        done = bytes(s.serial.all)[quit_start:]
        transcript.append(done)
        if not re.search(rb"run: pid \d+ exited \(0\)", done):
            fail("desktop did not exit 0: " + repr(done[-1500:]))
        if b"kernel panic" in bytes(s.serial.all).lower():
            fail("kernel panic in transcript")

        # ---- 9. shell read-back: store and live runtime ----------------
        clear_shell_line(s)
        out = run_cmd(s, "run /bin/settings show")
        transcript.append(out.encode())
        for needle in ('store: loaded', 'hostname=fern-gui', 'net.mode=dhcp',
                       'theme=ember', 'runtime hostname=fern-gui',
                       'net: source dhcp'):
            if needle not in out:
                fail(f"settings show missing {needle!r}:\n{out[-2500:]}")
        out = run_cmd(s, "run /bin/settings get net.ip")
        transcript.append(out.encode())
        if "10.0.2.40" not in out:
            fail(f"stored net.ip lost the valid static value:\n{out}")
        out = run_cmd(s, "run /bin/hostname")
        transcript.append(out.encode())
        if "fern-gui" not in out:
            fail(f"live hostname did not survive desktop quit:\n{out}")
        print("  PASS store/live read-back: hostname fern-gui, net.ip 10.0.2.40, "
              "theme ember, source dhcp")
    finally:
        transcript.append(bytes(s.serial.all))
        s.stop()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--keep", action="store_true", help="keep the QEMU session dir")
    args = ap.parse_args()

    if not os.path.exists(os.path.join(BUILD, "ferrum-bios.img")):
        print("missing build/ferrum-bios.img; run make", file=sys.stderr)
        return 2
    work = tempfile.mkdtemp(prefix="ferrum-settings-gui-")
    transcript: list[bytes] = []
    failures: list[str] = []
    log = os.path.join(BUILD, "settings-gui-test.log")
    try:
        disk = d.make_disk(work)
        print("== native Settings GUI: shortcut/launcher, fields, Apply/Revert, "
              "palette, QMP pixels ==")
        try:
            run_gui(disk, transcript, args.keep)
        except Exception as exc:  # noqa: BLE001 - report the harness failure
            failures.append(str(exc))
    finally:
        shutil.rmtree(work, ignore_errors=True)
        try:
            with open(log, "wb") as f:
                for part in transcript:
                    f.write(part)
        except OSError:
            pass
    if failures:
        for f in failures:
            print(f"  FAIL {f}")
        print(f"  log: {log}")
        print("SETTINGS-GUI: FAIL")
        return 1
    print("  PASS Settings shortcut + launcher, four panes, title and QMP pixels")
    print("  PASS hostname Apply then store; invalid hostname rejected untouched")
    print("  PASS DHCP/static Apply + invalid IPv4 rejection + Revert runtime/store")
    print("  PASS Ember palette applied live to a known top-bar pixel and stored")
    print("  PASS About release/ABI/non-security-boundary, Esc/Meta+W close, exit 0")
    print("  PASS shell read-back: hostname=fern-gui net.mode=dhcp theme=ember")
    print(f"  log: {log}")
    print("SETTINGS-GUI: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
