#!/usr/bin/env python3
"""FerrumOS IPv6 / NDP / SLAAC / external TCP test (BIOS, e1000, TCG).

Builds the static glibc `ipv6_probe`, injects it into a copy of the FFS2
image, assembles a fresh BIOS disk image with the existing parts, boots it with
QEMU user-net IPv6 enabled, and drives the shell:

    net
    ping6 ::1
    ping6 fe80::2
    ping6 fec0::2
    ipv6selftest
    linux /disk/bin/ipv6probe loopback
    linux /disk/bin/ipv6probe external <host-global-ipv6> <port>
    linux /disk/bin/netlinkprobe

Expected evidence:
  * boot log: link-local fe80::, router fe80::2 and a SLAAC global fec0::
  * ping6 ::1, fe80::2 and fec0::2: three ICMPv6 echo replies, 0% loss
  * ipv6selftest: every IPV6-SELFTEST-OK line, DONE failures=0, NDP counters
    prove RS/RA/NS/NA exchange, and the NDP cache holds both router addresses
  * loopback probe: IPV6-GUEST-OK failures=0 over ::1
  * netlink probe: NETLINK-GUEST-OK failures=0 with real RTM_GETLINK/GETADDR/
    GETROUTE dump replies, pid/seq, alignment, DONE, ACK and error checks
  * external probe: a real host IPv6 TCP server receives the exact guest
    payload and returns a reply; IPV6-EXTERNAL-OK failures=0.  If the host has
    no global IPv6 address that is reported as the environmental blocker and
    a labelled host-::1/slirp-fec0::2 fallback is used instead.
  * `net`: the IPv4 interface is still configured (no IPv4 regression)

The full serial transcript is written to build/ipv6-<mode>.log.

Usage: python3 tests/net/ipv6_test.py [--mode bios|uefi]
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
FS_BASE = os.path.join(BUILD, "ffs2.img")
KERNEL = os.path.join(BUILD, "kernel.bin")
STAGE1 = os.path.join(BUILD, "stage1.bin")
STAGE2 = os.path.join(BUILD, "stage2.bin")
ESP = os.path.join(BUILD, "efi-fat.img")
HOSTFS = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
PROMPT = rb"ferrum:[^\r\n]*# "
ANSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")
PANIC = re.compile(r"KERNEL PANIC|EXCEPTION [0-9]|triple fault", re.IGNORECASE)


def strip(data: bytes) -> str:
    return ANSI.sub(b"", data).decode("utf-8", "replace").replace("\r", "")


def run(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def host_global_ipv6() -> str | None:
    """Return a host global IPv6 address usable as an external test target.

    This does not require Internet access: QEMU/slirp connects to the host's
    own stack.  It does require the host to have a non-link-local IPv6
    address, which is exactly the environment capability being probed.
    """
    out = run(["ip", "-6", "-o", "addr", "show", "scope", "global"])
    if out.returncode != 0:
        return None
    cands = re.findall(r"inet6\s+([0-9a-fA-F:]+)/", out.stdout)
    for addr in cands:
        low = addr.lower()
        if low.startswith("fe80:") or low == "::1":
            continue
        return low
    return None


class V6Server:
    """One-shot IPv6 TCP server that records the accepted peer and payload."""

    def __init__(self, bind_addr: str, expect: bytes, reply: bytes):
        self.bind_addr = bind_addr
        self.expect = expect
        self.reply = reply
        self.sock = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind((bind_addr, 0, 0, 0))
        self.sock.listen(1)
        self.sock.settimeout(60)
        self.port = self.sock.getsockname()[1]
        self.peer: tuple | None = None
        self.data: bytes | None = None
        self.error: str | None = None
        self.thread = threading.Thread(target=self._serve, daemon=True)

    def _serve(self) -> None:
        try:
            conn, peer = self.sock.accept()
            self.peer = peer
            conn.settimeout(20)
            buf = b""
            while len(buf) < len(self.expect):
                chunk = conn.recv(len(self.expect) - len(buf))
                if not chunk:
                    break
                buf += chunk
            self.data = buf
            if buf == self.expect:
                conn.sendall(self.reply)
            conn.close()
        except Exception as exc:  # noqa: BLE001 - reported by the test
            self.error = f"{type(exc).__name__}: {exc}"
        finally:
            self.sock.close()

    def start(self) -> "V6Server":
        self.thread.start()
        return self

    def wait(self, timeout: float = 40.0) -> bool:
        self.thread.join(timeout)
        return not self.thread.is_alive() and self.data is not None

    def close(self) -> None:
        try:
            self.sock.close()
        except OSError:
            pass


class Serial:
    def __init__(self, path: str, timeout: float = 30.0):
        deadline = time.time() + timeout
        self.sock = None
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(path)
                s.settimeout(0.2)
                self.sock = s
                break
            except OSError:
                time.sleep(0.05)
        if self.sock is None:
            raise RuntimeError(f"cannot connect to QEMU serial socket {path}")
        self.buf = b""

    def wait(self, pattern, timeout: float = 300.0) -> bytes:
        rx = re.compile(pattern)
        end = time.time() + timeout
        while time.time() < end:
            try:
                data = self.sock.recv(65536)
            except socket.timeout:
                continue
            except OSError:
                return b""
            if not data:
                return b""
            self.buf += data
            m = rx.search(self.buf)
            if m:
                out = self.buf[: m.end()]
                self.buf = self.buf[m.end():]
                return out
        return b""

    def send(self, text: str, timeout: float = 300.0) -> bytes:
        self.sock.sendall(text.encode() + b"\n")
        return self.wait(PROMPT, timeout)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=("bios", "uefi"), default="bios")
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    for path in (FS_BASE, KERNEL, STAGE1, STAGE2, ESP, HOSTFS):
        if not os.path.exists(path):
            print(f"missing {path}; run `make` and `make hostfs`")
            return 2
    if shutil.which("gcc") is None:
        print("missing gcc")
        return 2

    work = tempfile.mkdtemp(prefix="ferrum-ipv6-")
    notes: list[str] = []
    failures: list[str] = []
    warnings: list[str] = []
    qemu = ser = None
    transcript = ""
    try:
        probe = os.path.join(work, "ipv6probe")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "ipv6_probe.c"), "-o", probe])
        if r.returncode != 0:
            raise RuntimeError(f"probe build failed:\n{r.stderr}")
        notes.append(f"built static glibc probe ({os.path.getsize(probe)} bytes)")

        netlink_probe = os.path.join(work, "netlinkprobe")
        r = run(["gcc", "-static", "-O2", "-no-pie",
                 os.path.join(HERE, "netlink_probe.c"), "-o", netlink_probe])
        if r.returncode != 0:
            raise RuntimeError(f"netlink probe build failed:\n{r.stderr}")
        notes.append(
            f"built static glibc netlink probe ({os.path.getsize(netlink_probe)} bytes)")

        fs = os.path.join(work, "ffs2.img")
        shutil.copyfile(FS_BASE, fs)
        r = run([HOSTFS, "--image", fs, "--put", probe, "/bin/ipv6probe"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put: {r.stderr}")
        r = run([HOSTFS, "--image", fs, "--put", netlink_probe, "/bin/netlinkprobe"])
        if r.returncode != 0:
            raise RuntimeError(f"hostfs --put netlink probe: {r.stderr}")
        notes.append("injected /bin/ipv6probe and /bin/netlinkprobe into a FFS2 copy")

        disk = os.path.join(work, "disk.img")
        r = run([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
                 "--stage1", STAGE1, "--stage2", STAGE2, "--kernel", KERNEL,
                 "--efi", ESP, "--fs", fs, "--out", disk, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"mkdisk: {r.stdout}{r.stderr}")
        r = run([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
                 "--image", disk, "--kernel", KERNEL, "--esp", ESP, "--size-mb", "512"])
        if r.returncode != 0:
            raise RuntimeError(f"fix_layout: {r.stdout}{r.stderr}")
        notes.append("assembled a hybrid BIOS/UEFI disk image with the probe")

        sock = os.path.join(work, "serial.sock")
        cmd = ["qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", "1024",
               "-smp", "1", "-display", "none", "-no-reboot",
               "-nic", "user,model=e1000,ipv6=on",
               "-serial", f"unix:{sock},server=on,wait=on",
               "-drive", f"file={disk},format=raw,if=ide"]
        if args.mode == "uefi":
            code = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
            var = os.path.join(work, "OVMF_VARS.4m.fd")
            shutil.copyfile("/usr/share/edk2/x64/OVMF_VARS.4m.fd", var)
            cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={code}",
                    "-drive", f"if=pflash,format=raw,file={var}"]
        qemu = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                stderr=subprocess.STDOUT,
                                start_new_session=True)
        ser = Serial(sock)
        boot = ser.wait(PROMPT, 300)
        transcript += strip(boot)
        if not boot:
            raise RuntimeError("boot did not reach the shell prompt")
        notes.append(f"{args.mode} boot reached the shell prompt")

        # ---- SLAAC at boot: link-local, router, global address ------------
        boot_text = strip(boot)
        im = re.search(
            r"net: ipv6 link-local=(\S+) router=(\S+) global=(\S+) slaac=(\S+)",
            boot_text,
        )
        ll_addr = global_addr = router_addr = None
        if not im:
            failures.append(
                "boot did not report the IPv6 link-local/SLAAC interface:\n"
                + boot_text[-2000:])
        else:
            ll_addr, router_addr, global_addr, slaac = im.groups()
            if not ll_addr.startswith("fe80:"):
                failures.append(f"link-local address is not fe80::/10: {ll_addr}")
            if router_addr != "fe80::2":
                failures.append(
                    f"router is {router_addr}, expected slirp fe80::2")
            if not global_addr.startswith("fec0:"):
                failures.append(
                    f"SLAAC global is {global_addr}, expected the fec0::/64 RA prefix")
            if slaac != "yes":
                failures.append(
                    f"boot SLAAC did not commit a global address (slaac={slaac})")
            if ll_addr.startswith("fe80:") and global_addr.startswith("fec0:") \
                    and router_addr == "fe80::2" and slaac == "yes":
                notes.append(
                    f"boot SLAAC: link-local {ll_addr}, router {router_addr}, "
                    f"global {global_addr}")

        # ---- IPv4 interface remains configured ---------------------------
        out = ser.send("net", 60)
        transcript += strip(out)
        text = strip(out)
        if "10.0.2.15" not in text or "255.255.255.0" not in text:
            failures.append(f"net did not report the IPv4 interface:\n{text[-1500:]}")
        else:
            notes.append("net: IPv4 10.0.2.15/255.255.255.0 still configured")

        # ---- ping6 ::1 ----------------------------------------------------
        out = ser.send("ping6 ::1", 120)
        transcript += strip(out)
        text = strip(out)
        replies = len(re.findall(r"32 bytes from ::1: icmp6_seq=\d+", text))
        if replies != 3:
            failures.append(
                f"ping6 ::1 produced {replies} replies (want 3):\n{text[-1500:]}")
        if "3 packets transmitted, 3 received, 0% packet loss" not in text:
            failures.append(f"ping6 ::1 statistics wrong:\n{text[-1500:]}")
        if replies == 3:
            notes.append("ping6 ::1: 3/3 ICMPv6 echo replies, 0% loss")

        # ---- NDP + ICMPv6 to the slirp router over the real link ----------
        for target, label in (("fe80::2", "link-local router"),
                              ("fec0::2", "SLAAC on-link router")):
            out = ser.send(f"ping6 {target}", 120)
            transcript += strip(out)
            text = strip(out)
            got = len(re.findall(
                rf"32 bytes from {re.escape(target)}: icmp6_seq=\d+", text))
            if got != 3:
                failures.append(
                    f"ping6 {target} ({label}) produced {got} replies (want 3):\n"
                    + text[-1500:])
            elif f"3 packets transmitted, 3 received, 0% packet loss" not in text:
                failures.append(f"ping6 {target} statistics wrong:\n{text[-1500:]}")
            else:
                notes.append(
                    f"ping6 {target}: 3/3 after real NDP neighbour resolution ({label})")

        # ---- in-kernel malformed-packet / loopback self-test ---------------
        out = ser.send("ipv6selftest", 180)
        transcript += strip(out)
        text = strip(out)
        if "IPV6-SELFTEST-DONE failures=0" not in text:
            failures.append(f"ipv6selftest did not pass:\n{text[-3000:]}")
        if "IPV6-SELFTEST-FAIL" in text:
            failures.append("ipv6selftest reported FAIL lines")
        for marker in (
            "IPV6-SELFTEST-OK parse-loopback",
            "IPV6-SELFTEST-OK icmpv6-echo-request-answered",
            "IPV6-SELFTEST-OK reject-truncated-header",
            "IPV6-SELFTEST-OK reject-bad-version",
            "IPV6-SELFTEST-OK reject-oversized-payload",
            "IPV6-SELFTEST-OK reject-fragment-header",
            "IPV6-SELFTEST-OK reject-bad-ext-length",
            "IPV6-SELFTEST-OK reject-icmpv6-bad-checksum",
            "IPV6-SELFTEST-OK reject-udp6-bad-checksum",
            "IPV6-SELFTEST-OK accept-hop-by-hop-udp6",
            "IPV6-SELFTEST-OK udp6-sendto-builder-checksum",
            "IPV6-SELFTEST-OK udp6-recvfrom-source",
            "IPV6-SELFTEST-OK connect-tcp6",
            "IPV6-SELFTEST-OK accept-tcp6",
            "IPV6-SELFTEST-OK recv-tcp6",
            "IPV6-SELFTEST-OK reject-tcp6-bad-checksum-no-child",
            "IPV6-SELFTEST-OK accept-tcp6-good-syn-creates-child",
            "IPV6-SELFTEST-OK socket-count-restored",
        ):
            if marker not in text:
                failures.append(f"ipv6selftest missing marker: {marker}")
        if "IPV6-SELFTEST-DONE failures=0" in text and "IPV6-SELFTEST-FAIL" not in text:
            notes.append("ipv6selftest: 26 checks, malformed IPv6 rejected safely")

        # ---- NDP/SLAAC state and counters from the live stack -------------
        ims = re.findall(
            r"IPV6-IFACE link-local=(\S+) global=(\S+) prefix=(\S+)/(\d+) router=(\S+)",
            text)
        sms = re.findall(
            r"IPV6-NDP-STATS rs_tx=(\d+) ra_rx=(\d+) ns_tx=(\d+) na_rx=(\d+) "
            r"na_tx=(\d+) dad_conflicts=(\d+)", text)
        ndp_lines = re.findall(
            r"IPV6-NDP ([0-9a-fA-F:]+) ([0-9a-f:]+) router=(\d)", text)
        if not ims:
            failures.append("ipv6selftest did not print IPV6-IFACE state")
        else:
            i_ll, i_global, i_prefix, i_plen, i_router = ims[-1]
            if i_ll != ll_addr:
                failures.append(
                    f"selftest link-local {i_ll} != boot link-local {ll_addr}")
            if i_global != global_addr:
                failures.append(
                    f"selftest global {i_global} != boot SLAAC {global_addr}")
            if i_prefix != "fec0::" or i_plen != "64":
                failures.append(
                    f"prefix {i_prefix}/{i_plen}, expected fec0::/64 from the RA")
            if i_router != "fe80::2":
                failures.append(f"selftest router {i_router}, expected fe80::2")
        if not sms:
            failures.append("ipv6selftest did not print IPV6-NDP-STATS")
        else:
            rs, ra, ns, na, natx, dad = (int(x) for x in sms[-1])
            if rs < 1 or ra < 1:
                failures.append(
                    f"NDP RS/RA counters rs_tx={rs} ra_rx={ra} (want >=1 each)")
            if ns < 1 or na < 1:
                failures.append(
                    f"NDP NS/NA counters ns_tx={ns} na_rx={na} (want >=1 each)")
            if natx < 1:
                failures.append("no Neighbor Advertisement was transmitted")
            if dad != 0:
                failures.append(f"unexpected DAD conflicts: {dad}")
            if rs >= 1 and ra >= 1 and ns >= 1 and na >= 1 and natx >= 1 \
                    and dad == 0:
                notes.append(
                    f"NDP counters: rs_tx={rs} ra_rx={ra} ns_tx={ns} "
                    f"na_rx={na} na_tx={natx} dad_conflicts=0")
        seen = {ip.lower(): (mac, int(rtr)) for ip, mac, rtr in ndp_lines}
        for want in ("fe80::2", "fec0::2"):
            if want not in seen:
                failures.append(f"NDP cache has no entry for {want}: {ndp_lines}")
        if "fe80::2" in seen and "fec0::2" in seen:
            notes.append(
                "NDP cache: fe80::2 -> {} (router={}), fec0::2 -> {} (router={})".format(
                    *seen["fe80::2"], *seen["fec0::2"]))

        # ---- Linux ABI AF_INET6 socket probe -------------------------------
        out = ser.send("linux /disk/bin/ipv6probe loopback", 240)
        transcript += strip(out)
        text = strip(out)
        if "IPV6-GUEST-OK failures=0" not in text:
            failures.append(f"AF_INET6 probe did not pass:\n{text[-3000:]}")
        if "IPV6-PROBE-FAIL" in text:
            failures.append("AF_INET6 probe reported FAIL lines")
        for marker in (
            "IPV6-PROBE-OK tcp6-so-domain-af-inet6",
            "IPV6-PROBE-OK tcp6-ipv6-v6only-default-0",
            "IPV6-PROBE-OK tcp6-set-v6only-1",
            "IPV6-PROBE-OK tcp6-set-v6only-0",
            "IPV6-PROBE-OK tcp6-v6only-reads-back-0",
            "IPV6-PROBE-OK tcp6-bind-::1",
            "IPV6-PROBE-OK tcp6-getsockname",
            "IPV6-PROBE-OK tcp6-listen",
            "IPV6-PROBE-OK tcp6-connect",
            "IPV6-PROBE-OK tcp6-getpeername",
            "IPV6-PROBE-OK tcp6-send",
            "IPV6-PROBE-OK tcp6-recv",
            "IPV6-PROBE-OK tcp6-child-exit",
            "IPV6-PROBE-OK udp6-bind-server",
            "IPV6-PROBE-OK udp6-client-getsockname",
            "IPV6-PROBE-OK udp6-sendto",
            "IPV6-PROBE-OK udp6-recvfrom-source",
            "IPV6-PROBE-OK udp6-server-reply",
            "IPV6-PROBE-OK udp6-poll-readable",
            "IPV6-PROBE-OK udp6-recv-reply-source",
            "IPV6-PROBE-OK bind-nonlocal-eaddrnotavail",
            "IPV6-PROBE-OK connect-nonlocal-enetunreach",
            "IPV6-PROBE-OK bind-short-sockaddr-einval",
        ):
            if marker not in text:
                failures.append(f"AF_INET6 probe missing marker: {marker}")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("AF_INET6 probe did not exit 0")
        if "IPV6-GUEST-OK failures=0" in text:
            notes.append("AF_INET6 Linux ABI probe: TCP/UDP over ::1 passed")

        # ---- NETLINK_ROUTE dumps: link/addr/route --------------------------
        out = ser.send("linux /disk/bin/netlinkprobe", 240)
        transcript += strip(out)
        text = strip(out)
        if "NETLINK-GUEST-OK failures=0" not in text:
            failures.append(f"NETLINK_ROUTE probe did not pass:\n{text[-3500:]}")
        if "NETLINK-PROBE-FAIL" in text:
            failures.append("NETLINK_ROUTE probe reported FAIL lines")
        for marker in (
            "NETLINK-PROBE-OK socket-af-netlink-route",
            "NETLINK-PROBE-OK bind",
            "NETLINK-PROBE-OK getsockname-pid",
            "NETLINK-PROBE-OK so-domain-af-netlink",
            "NETLINK-PROBE-OK so-type-sock-raw",
            "NETLINK-PROBE-OK link-eth0",
            "NETLINK-PROBE-OK link-lo",
            "NETLINK-PROBE-OK link-dump-done",
            "NETLINK-PROBE-OK addr-ipv4",
            "NETLINK-PROBE-OK addr-ipv6-linklocal",
            "NETLINK-PROBE-OK addr-ipv6-slaac",
            "NETLINK-PROBE-OK addr-loopback-v4",
            "NETLINK-PROBE-OK addr-loopback-v6",
            "NETLINK-PROBE-OK addr-dump-complete",
            "NETLINK-PROBE-OK addr-slaac-iid-matches-linklocal",
            "NETLINK-PROBE-OK addr-linklocal-eui64-from-mac",
            "NETLINK-PROBE-OK route-ipv4-default",
            "NETLINK-PROBE-OK route-ipv4-connected",
            "NETLINK-PROBE-OK route-ipv6-default",
            "NETLINK-PROBE-OK route-ipv6-slaac-prefix",
            "NETLINK-PROBE-OK route-ipv6-linklocal-prefix",
            "NETLINK-PROBE-OK route-loopback-v4",
            "NETLINK-PROBE-OK route-loopback-v6",
            "NETLINK-PROBE-OK route-dump-complete",
            "NETLINK-PROBE-OK ack-nondump-getlink",
            "NETLINK-PROBE-OK error-unsupported-eopnotsupp",
            "NETLINK-PROBE-OK error-short-header-einval",
        ):
            if marker not in text:
                failures.append(f"NETLINK_ROUTE probe missing marker: {marker}")
        if not re.search(r"linux: pid \d+ exited \(0\)", text):
            failures.append("NETLINK_ROUTE probe did not exit 0")
        if "NETLINK-GUEST-OK failures=0" in text \
                and "NETLINK-PROBE-FAIL" not in text:
            notes.append(
                "NETLINK_ROUTE: link/addr/route dumps, pid/seq, alignment, "
                "DONE and ACK/error replies verified")

        # ---- external IPv6 TCP: guest -> NDP router -> slirp -> host stack --
        ext = host_global_ipv6()
        external_ok = False
        if ext is not None:
            srv = V6Server(ext, b"v6-ext-hello", b"v6-ext-ok").start()
            try:
                out = ser.send(
                    f"linux /disk/bin/ipv6probe external {ext} {srv.port}", 240)
                transcript += strip(out)
                text = strip(out)
                if "IPV6-EXTERNAL-OK failures=0" not in text:
                    failures.append(
                        f"external IPv6 TCP to {ext} port {srv.port} "
                        f"did not pass:\n{text[-2500:]}")
                if "IPV6-PROBE-FAIL" in text:
                    failures.append("external IPv6 probe reported FAIL lines")
                for marker in (
                    "IPV6-PROBE-OK external-tcp6-socket",
                    "IPV6-PROBE-OK external-tcp6-connect",
                    "IPV6-PROBE-OK external-tcp6-getsockname-global",
                    "IPV6-PROBE-OK external-tcp6-send",
                    "IPV6-PROBE-OK external-tcp6-recv",
                ):
                    if marker not in text:
                        failures.append(
                            f"external IPv6 probe missing marker: {marker}")
                m = re.search(r"IPV6-PROBE-INFO external-source=(\S+)", text)
                if not m:
                    failures.append("external probe did not report its source address")
                else:
                    src = m.group(1)
                    if src == "::1" or src.startswith("fe80:"):
                        failures.append(
                            f"external source {src} is not the SLAAC global address")
                    elif not src.startswith("fec0:"):
                        failures.append(
                            f"external source {src} is outside the SLAAC prefix")
                if not re.search(r"linux: pid \d+ exited \(0\)", text):
                    failures.append("external IPv6 probe did not exit 0")
                if not srv.wait(10):
                    failures.append(
                        "host IPv6 server did not receive the guest payload "
                        f"(error={srv.error}, peer={srv.peer}, data={srv.data!r})")
                elif srv.data != b"v6-ext-hello":
                    failures.append(
                        f"host IPv6 server received {srv.data!r}, expected v6-ext-hello")
                elif "IPV6-EXTERNAL-OK failures=0" in text \
                        and not PANIC.search(text):
                    external_ok = True
                    notes.append(
                        f"external IPv6 TCP: guest {m.group(1) if m else '?'} -> "
                        f"[{ext}]:{srv.port} -> host server; payload verified "
                        f"(peer={srv.peer[0]}:{srv.peer[1]})")
            finally:
                srv.close()
        if not external_ok:
            # Environment fallback: slirp maps fec0::2 to the host's ::1, so a
            # host loopback server still proves guest NDP/SLAAC/TCP into the
            # slirp stack.  This is not internet IPv6 and is labelled as such.
            warnings.append(
                "no usable host global IPv6 address; external egress not proven")
            srv = V6Server("::1", b"v6-ext-hello", b"v6-ext-ok").start()
            try:
                out = ser.send(
                    f"linux /disk/bin/ipv6probe external fec0::2 {srv.port}", 240)
                transcript += strip(out)
                text = strip(out)
                if "IPV6-EXTERNAL-OK failures=0" not in text:
                    failures.append(
                        "virtual-host IPv6 TCP fallback did not pass:\n"
                        + text[-2500:])
                if not srv.wait(10) or srv.data != b"v6-ext-hello":
                    failures.append(
                        "host ::1 server did not receive the guest payload "
                        f"(error={srv.error}, peer={srv.peer}, data={srv.data!r})")
                elif "IPV6-EXTERNAL-OK failures=0" in text:
                    notes.append(
                        "external IPv6 TCP fallback: guest -> fec0::2 -> "
                        "slirp -> host ::1 server; payload verified")
            finally:
                srv.close()

        # ---- clean shutdown ------------------------------------------------
        try:
            ser.send("shutdown", 60)
        except Exception:  # noqa: BLE001 - QEMU exits and closes the socket
            pass

        all_text = transcript
        if PANIC.search(all_text):
            failures.append("kernel panic/exception detected in serial transcript")
        if "IPV6-SELFTEST-FAIL" in all_text or "IPV6-PROBE-FAIL" in all_text:
            failures.append("FAIL marker found in serial transcript")
    finally:
        if qemu is not None:
            try:
                qemu.terminate()
                qemu.wait(timeout=10)
            except Exception:  # noqa: BLE001
                try:
                    qemu.kill()
                except Exception:  # noqa: BLE001
                    pass
        log = os.path.join(BUILD, f"ipv6-{args.mode}.log")
        with open(log, "w") as fh:
            fh.write(transcript)
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)

    print("== IPv6 M1 test ==")
    for note in notes:
        print(f"PASS: {note}")
    for warning in warnings:
        print(f"WARN: {warning}", file=sys.stderr)
    if failures:
        for failure in failures:
            print(f"FAIL: {failure}", file=sys.stderr)
        print(f"IPv6 test FAILED ({len(failures)} failure(s)); log: "
              f"build/ipv6-{args.mode}.log", file=sys.stderr)
        return 1
    print(f"IPv6 test PASSED (log: build/ipv6-{args.mode}.log)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
