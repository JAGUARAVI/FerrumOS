#!/usr/bin/env python3
"""FerrumOS terminal coding-agent gate (BIOS + UEFI, QEMU TCG).

Runnable matrix:
  * Node 22.21.1 (Fedora PIE) on the Linux ABI: version, async fs/event loop,
    DNS + local HTTP/HTTPS, and a real TLS 1.3 request;
  * git 2.43.0 and ripgrep 16.0.0 driven from that runtime;
  * Claude Code 2.1.112 (the last npm/Node entry point) under Node 22:
    --version, --help, auth status, a seeded user-agent config discovered by
    `claude agents`, a real HTTPS request to the gate's local endpoint (the
    endpoint returns HTTP 400 with a marker body, so this proves request
    construction without fabricating a model response), and a real PTY TUI;
  * a fresh-config Claude Code PTY showing the onboarding/trust screen;
  * a QMP screendump of the painted TUI on the kernel framebuffer;
  * the upstream standalone OpenCode 2.4.3 and Claude Code 2.1.332 Bun
    binaries staged and executed, with the exact kernel loader rejection
    recorded (they are not claimed as runs).

`--no-boot` fetches and runs the host ELF preflight only.  `--firmware
bios|uefi|both` selects the guest firmware (default both).  `--strict` turns
any blocker that is not the documented native-Bun ELF limit into a failure.

No API key is used.  The local HTTPS endpoint records only method/path/status
and the TLS version; it never receives a model response and none is invented.
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import http.server
import ipaddress
import json
import os
import re
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BUILD = os.path.join(ROOT, "build")
CACHE = os.path.join(BUILD, "cli-agents", "cache")
TEST_TMP = os.environ.get("TEST_TMPDIR") or tempfile.gettempdir()
PROMPT = b"ferrum:/# "
# Hosts running several TCG guests in parallel are much slower than an idle
# workstation; every guest-side timeout is multiplied by this scale.
SCALE = float(os.environ.get("CLI_AGENTS_TIMEOUT_SCALE") or 1)
HTTP_PORT = int(os.environ.get("CLI_AGENTS_HTTP_PORT") or 18080)
HTTPS_PORT = int(os.environ.get("CLI_AGENTS_HTTPS_PORT") or 18443)
IMAGE_MB = 768
NATIVE_MB = 1024
SCRATCH_MB = 64
BOOT_MB = 256
STAGE_VERSION = "cli-agents-3"
QEMU = os.path.join(ROOT, "tools", "qemu-slots", "qemu-system-x86_64")
OVMF_CODE = "/usr/share/edk2/x64/OVMF_CODE.4m.fd"
OVMF_VARS = "/usr/share/edk2/x64/OVMF_VARS.4m.fd"

sys.path.insert(0, HERE)
import artifacts  # noqa: E402
import preflight  # noqa: E402


class Fail(RuntimeError):
    pass


def log(msg: str) -> None:
    print(msg, flush=True)


def sha256_file(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def run_cmd(cmd, cwd=None):
    r = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE,
                       stderr=subprocess.STDOUT, text=True)
    if r.returncode != 0:
        raise Fail(f"{' '.join(cmd)} failed ({r.returncode}):\n{r.stdout[-3000:]}")
    return r.stdout


def build_guest_bins() -> list[tuple[str, str, int]]:
    """Compile the small static Linux-ABI test helpers on the host."""
    os.makedirs(CACHE, exist_ok=True)
    cc = shutil.which("gcc") or shutil.which("cc")
    if not cc:
        raise Fail("gcc is required for the guest PTY/timeout helpers")
    out = []
    for name in ("runlimit2", "ptycli", "ptyrun"):
        src = os.path.join(HERE, name + ".c")
        exe = os.path.join(CACHE, name)
        if not (os.path.exists(exe) and os.path.getmtime(exe) >= os.path.getmtime(src)):
            run_cmd([cc, "-static", "-O2", "-no-pie", "-o", exe, src])
        out.append((exe, "/bin/" + name, 0o755))
    return out


def boot_image() -> str:
    os.makedirs(CACHE, exist_ok=True)
    out = os.path.join(CACHE, "boot.img")
    key = hashlib.sha256()
    for rel in ("kernel.bin", "stage1.bin", "stage2.bin", "efi-fat.img"):
        p = os.path.join(BUILD, rel)
        if not os.path.exists(p):
            raise Fail(f"missing {p}; run `make` first")
        key.update(rel.encode())
        key.update(sha256_file(p).encode())
    key = key.hexdigest()[:16]
    stamp = out + ".key"
    if os.path.exists(out) and os.path.exists(stamp) and open(stamp).read().strip() == key:
        return out
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    run_cmd([sys.executable, os.path.join(ROOT, "tools", "mkdisk.py"),
             "--stage1", os.path.join(BUILD, "stage1.bin"),
             "--stage2", os.path.join(BUILD, "stage2.bin"),
             "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--efi", os.path.join(BUILD, "efi-fat.img"),
             "--out", tmp, "--size-mb", str(BOOT_MB)])
    run_cmd([sys.executable, os.path.join(ROOT, "tests", "net", "fix_layout.py"),
             "--image", tmp, "--kernel", os.path.join(BUILD, "kernel.bin"),
             "--esp", os.path.join(BUILD, "efi-fat.img"), "--size-mb", str(BOOT_MB)])
    os.replace(tmp, out)
    with open(stamp, "w") as fh:
        fh.write(key + "\n")
    log(f"cli-agents: boot image {out}")
    return out


def _ffs2_image(out: str, size_mb: int, label: str,
                manifest: list[tuple[str, str, int]]) -> str:
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    run_cmd([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", tmp, "--size-mb", str(size_mb), "--label", label])
    plist = tmp + ".tsv"
    with open(plist, "w") as fh:
        for host, guest, _mode in manifest:
            fh.write(f"{host}\t{guest}\n")
    run_cmd([os.path.join(ROOT, "hostfs", "target", "release", "hostfs"),
             "--image", tmp, "--put-list", plist])
    os.unlink(plist)
    os.replace(tmp, out)
    return out


def data_image(a: artifacts.Artifacts, extras, rebuild=False) -> str:
    os.makedirs(CACHE, exist_ok=True)
    manifest = a.stage_manifest(extras)
    key = hashlib.sha256(STAGE_VERSION.encode())
    key.update(open(os.path.join(HERE, "pins.json"), "rb").read())
    for host, guest, mode in manifest:
        key.update(f"{host}\t{guest}\t{mode}\n".encode())
        if guest != "/etc/ssl/certs/ca-certificates.crt":
            key.update(sha256_file(host).encode())
    key = key.hexdigest()[:16]
    out = os.path.join(CACHE, f"runtime-{key}.img")
    if not rebuild and os.path.exists(out):
        return out
    log(f"cli-agents: building {IMAGE_MB} MiB runtime FFS2 image")
    _ffs2_image(out, IMAGE_MB, "CLIAGENTS", manifest)
    return out


def native_image(a: artifacts.Artifacts, rebuild=False) -> str:
    os.makedirs(CACHE, exist_ok=True)
    manifest = a.native_manifest()
    key = hashlib.sha256((STAGE_VERSION + "native").encode())
    for host, guest, mode in manifest:
        key.update(f"{host}\t{guest}\t{mode}\n".encode())
        key.update(sha256_file(host).encode())
    key = key.hexdigest()[:16]
    out = os.path.join(CACHE, f"native-{key}.img")
    if not rebuild and os.path.exists(out):
        return out
    log(f"cli-agents: building {NATIVE_MB} MiB native-agent FFS2 image")
    _ffs2_image(out, NATIVE_MB, "CLINATIVE", manifest)
    return out


def scratch_image() -> str:
    """Writable FFS2 workspace with the seeded Claude HOME.

    The guest root is the initrd: /bin/mkdir and /bin/cp are native-ABI
    programs and a Linux-ABI dash cannot exec them.  Stage the user config as
    real files on the writable volume instead of creating it from coreutils.
    """
    os.makedirs(CACHE, exist_ok=True)
    out = os.path.join(CACHE, "scratch.img")
    stamp = out + ".key"
    guest = os.path.join(HERE, "guest")
    manifest = [
        (os.path.join(guest, "claude.json"), "/home/.claude.json", 0o644),
        (os.path.join(guest, "ferrum-probe.md"),
         "/home/.claude/agents/ferrum-probe.md", 0o644),
    ]
    keep = os.path.join(CACHE, "home-fresh.keep")
    with open(keep, "w") as fh:
        fh.write("fresh HOME\n")
    manifest.append((keep, "/home-fresh/.keep", 0o644))
    key = hashlib.sha256(f"{STAGE_VERSION}-{SCRATCH_MB}".encode())
    for host, guest_path, mode in manifest:
        key.update(f"{host}\t{guest_path}\t{mode}\n".encode())
        key.update(sha256_file(host).encode())
    key = key.hexdigest()[:16]
    if os.path.exists(out) and os.path.exists(stamp) and open(stamp).read().strip() == key:
        return out
    log(f"cli-agents: {SCRATCH_MB} MiB writable scratch FFS2 image {out}")
    _ffs2_image(out, SCRATCH_MB, "CLIWORK", manifest)
    with open(stamp, "w") as fh:
        fh.write(key + "\n")
    return out


def inject_ca(fs: str, ca_pem: str, public_pem: str) -> None:
    bundle = os.path.join(CACHE, "ca-bundle.pem")
    with open(bundle, "wb") as out:
        with open(public_pem, "rb") as fh:
            out.write(fh.read())
        out.write(b"\n")
        with open(ca_pem, "rb") as fh:
            out.write(fh.read())
    h = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    run_cmd([h, "--image", fs, "--put", bundle, "/cli/test/ca-bundle.pem"])
    run_cmd([h, "--image", fs, "--put", ca_pem, "/cli/test/test-ca.pem"])


def inject_probe_ports(fs: str) -> None:
    """Record the ports this run bound on the runtime volume.

    A parallel lane can override CLI_AGENTS_HTTP_PORT/CLI_AGENTS_HTTPS_PORT;
    the guest wrappers read these files instead of assuming 18080/18443.
    """
    h = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    for name, value in (("http-port", HTTP_PORT), ("https-port", HTTPS_PORT)):
        path = os.path.join(CACHE, name + ".txt")
        with open(path, "w") as fh:
            fh.write(str(value) + "\n")
        run_cmd([h, "--image", fs, "--put", path, f"/cli/test/{name}"])


def make_test_pki():
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import rsa
    from cryptography.x509.oid import NameOID
    import datetime as dt
    d = os.path.join(CACHE, "test-pki")
    os.makedirs(d, exist_ok=True)
    ca_pem, ca_key = os.path.join(d, "ca.pem"), os.path.join(d, "ca.key")
    cert_pem, cert_key = os.path.join(d, "cert.pem"), os.path.join(d, "cert.key")
    if all(os.path.exists(p) for p in (ca_pem, ca_key, cert_pem, cert_key)):
        return ca_pem, cert_pem, cert_key
    now, end = dt.datetime(2020, 1, 1, tzinfo=dt.timezone.utc), dt.datetime(2040, 1, 1, tzinfo=dt.timezone.utc)
    cak = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    can = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "FerrumOS CLI Agents Test CA")])
    ca = (x509.CertificateBuilder().subject_name(can).issuer_name(can)
          .public_key(cak.public_key()).serial_number(x509.random_serial_number())
          .not_valid_before(now).not_valid_after(end)
          .add_extension(x509.BasicConstraints(ca=True, path_length=None), critical=True)
          .sign(cak, hashes.SHA256()))
    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "cli-agents.ferrum.test")])
    cert = (x509.CertificateBuilder().subject_name(name).issuer_name(ca.subject)
            .public_key(key.public_key()).serial_number(x509.random_serial_number())
            .not_valid_before(now).not_valid_after(end)
            .add_extension(x509.SubjectAlternativeName([
                x509.IPAddress(ipaddress.IPv4Address("10.0.2.2")),
                x509.IPAddress(ipaddress.IPv4Address("127.0.0.1")),
                x509.DNSName("localhost"),
                x509.DNSName("cli-agents.ferrum.test")]), critical=False)
            .sign(cak, hashes.SHA256()))
    open(ca_pem, "wb").write(ca.public_bytes(serialization.Encoding.PEM))
    open(ca_key, "wb").write(cak.private_bytes(serialization.Encoding.PEM,
        serialization.PrivateFormat.TraditionalOpenSSL, serialization.NoEncryption()))
    open(cert_pem, "wb").write(cert.public_bytes(serialization.Encoding.PEM))
    open(cert_key, "wb").write(key.private_bytes(serialization.Encoding.PEM,
        serialization.PrivateFormat.TraditionalOpenSSL, serialization.NoEncryption()))
    return ca_pem, cert_pem, cert_key


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    records: list = []
    lock = threading.Lock()

    def log_message(self, *_a):
        pass

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except (ssl.SSLError, ConnectionResetError, BrokenPipeError):
            # The CLI aborts a request after the deliberate 400; a TLS EOF is
            # expected and must not spam the gate log.
            self.close_connection = True

    def _send(self, status, body, ctype="text/plain; charset=utf-8"):
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (ssl.SSLError, ConnectionResetError, BrokenPipeError):
            pass

    def _record(self, method, status):
        ss = self.connection if isinstance(self.connection, ssl.SSLSocket) else None
        with self.lock:
            self.records.append({"kind": "https" if ss else "http",
                                 "method": method, "path": self.path,
                                 "status": status,
                                 "tls_version": ss.version() if ss else None,
                                 "alpn": ss.selected_alpn_protocol() if ss else None})

    def do_GET(self):
        if self.path.startswith("/cli-probe"):
            body = b"CLI-AGENTS-HTTPS-OK" if isinstance(self.connection, ssl.SSLSocket) else b"CLI-AGENTS-HTTP-OK"
            self._send(200, body)
            self._record("GET", 200)
        else:
            self._send(404, b"not found")
            self._record("GET", 404)

    def do_POST(self):
        # The Messages API path Claude Code uses.  The body is never stored or
        # echoed; only the method/path/status/TLS facts are recorded.
        if self.path.startswith("/v1/messages"):
            body = b'{"type":"error","error":{"type":"invalid_request_error","message":"CLI-AGENTS-PROBE"}}'
            self._send(400, body, "application/json")
            self._record("POST", 400)
        else:
            self._send(404, b"not found")
            self._record("POST", 404)


def start_servers(cert_pem, cert_key):
    Handler.records.clear()
    httpd = Server(("0.0.0.0", HTTP_PORT), Handler)
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    ctx.load_cert_chain(cert_pem, cert_key)
    ctx.set_alpn_protocols(["http/1.1"])
    httpsd = Server(("0.0.0.0", HTTPS_PORT), Handler)
    httpsd.socket = ctx.wrap_socket(httpsd.socket, server_side=True)
    for s in (httpd, httpsd):
        threading.Thread(target=s.serve_forever, daemon=True).start()
    return httpd, httpsd


class QMP:
    """Minimal QMP client: capabilities + screendump."""

    def __init__(self, path):
        end = time.time() + 30
        while True:
            try:
                self.sock = socket.socket(socket.AF_UNIX)
                self.sock.connect(path)
                break
            except OSError:
                if time.time() > end:
                    raise Fail(f"QMP socket did not appear: {path}")
                time.sleep(0.05)
        self.sock.settimeout(30)
        self.buf = b""
        self._read_json()
        self.cmd("qmp_capabilities")

    def _read_json(self):
        while b"\n" not in self.buf:
            d = self.sock.recv(65536)
            if not d:
                raise Fail("QMP closed")
            self.buf += d
        line, _, rest = self.buf.partition(b"\n")
        self.buf = rest
        return json.loads(line)

    def cmd(self, name, args=None):
        msg = {"execute": name}
        if args is not None:
            msg["arguments"] = args
        self.sock.sendall((json.dumps(msg) + "\n").encode())
        while True:
            resp = self._read_json()
            if "return" in resp or "error" in resp:
                if "error" in resp:
                    raise Fail(f"QMP {name}: {resp['error']}")
                return resp["return"]

    def screendump(self, path):
        self.cmd("screendump", {"filename": path})
        end = time.time() + 20
        while time.time() < end:
            if os.path.exists(path) and os.path.getsize(path) > 100:
                return
            time.sleep(0.05)
        raise Fail(f"screendump missing: {path}")

    def close(self):
        try:
            self.sock.close()
        except OSError:
            pass


class Qemu:
    def __init__(self, boot, fs, native, scratch, firmware="bios", mem=2048):
        self.dir = tempfile.mkdtemp(prefix="cli-agents-qemu-", dir=TEST_TMP)
        self.sock = os.path.join(self.dir, "serial.sock")
        self.qmp_path = os.path.join(self.dir, "qmp.sock")
        self.boot, self.fs, self.native, self.scratch = boot, fs, native, scratch
        self.firmware, self.mem = firmware, mem
        self.buf = b""
        self.proc = None
        self.err = None
        self.ser = None
        self.qmp = None
        self.alive = False

    def start(self):
        cmd = [QEMU, "-M", "q35", "-cpu", "max", "-m", str(self.mem),
               "-smp", "1", "-display", "none", "-no-reboot", "-vga", "std",
               "-serial", f"unix:{self.sock},server=on,wait=on",
               "-qmp", f"unix:{self.qmp_path},server=on,wait=off",
               "-nic", "user,model=e1000"]
        if self.firmware == "uefi":
            for fw, what in ((OVMF_CODE, "OVMF code"), (OVMF_VARS, "OVMF vars")):
                if not os.path.exists(fw):
                    raise Fail(f"missing {what} firmware: {fw}")
            self.vars = os.path.join(self.dir, "OVMF_VARS.4m.fd")
            shutil.copyfile(OVMF_VARS, self.vars)
            cmd += ["-drive", f"if=pflash,format=raw,readonly=on,file={OVMF_CODE}",
                    "-drive", f"if=pflash,format=raw,file={self.vars}"]
        for idx, img in ((0, self.boot), (1, self.fs),
                         (2, self.native), (3, self.scratch)):
            cmd += ["-drive", f"file={img},format=raw,if=ide,index={idx},snapshot=on"]
        self.err = open(os.path.join(self.dir, "qemu.err"), "wb")
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=self.err,
                                     env=dict(os.environ, QEMU_SLOTS=os.environ.get("QEMU_SLOTS", "1")))
        deadline = time.time() + 300
        while time.time() < deadline:
            if self.proc.poll() is not None:
                break
            try:
                s = socket.socket(socket.AF_UNIX)
                s.connect(self.sock)
                s.settimeout(0.05)
                self.ser = s
                self.alive = True
                self.qmp = QMP(self.qmp_path)
                return
            except OSError:
                time.sleep(0.05)
        self.stop()
        raise Fail(f"QEMU serial socket did not appear ({self.firmware})")

    def read_until(self, pattern, timeout):
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None:
                break
            try:
                d = self.ser.recv(65536)
                if d:
                    self.buf += d
            except socket.timeout:
                pass
            if re.search(pattern, self.buf):
                return True
        return False

    def send(self, text, timeout=60):
        # The console echoes one byte at a time and, on a contended TCG host,
        # an echo can take seconds (the scheduler may not run the shell before
        # a guest process finishes).  This is a per-echo-byte ceiling, not the
        # command's completion budget: the caller's `run()` timeout still
        # bounds the command itself.  Scale it with the host's contention.
        timeout = max(float(timeout), 60.0) * SCALE
        time.sleep(0.2)
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + timeout
            seen = False
            while time.time() < deadline:
                if self.proc.poll() is not None:
                    raise Fail(f"QEMU exited while sending {text!r}")
                try:
                    d = self.ser.recv(65536)
                except socket.timeout:
                    continue
                if d:
                    self.buf += d
                    if want in self.buf[start:]:
                        seen = True
                        break
            if not seen:
                raise Fail(f"serial echo timeout after {text!r}")
            if ch == 0x0a:
                nl = self.buf.find(b"\n", start)
                if nl >= 0:
                    self.buf = self.buf[nl + 1:]

    def start_cmd(self, text):
        """Send a command without waiting for the prompt (async tools).

        The line is paced at 1 ms/byte so a long command cannot overrun the
        kernel's serial input ring under TCG.
        """
        self.buf = b""
        for b in (text + "\n").encode():
            self.ser.sendall(bytes([b]))
            time.sleep(0.001)

    def run(self, cmd, timeout):
        self.buf = b""
        self.send(cmd)
        ok = self.read_until(re.escape(PROMPT), timeout)
        text = self.buf.decode("utf-8", "replace")
        self.buf = b""
        return ok, text

    def stop(self):
        self.alive = False
        if self.qmp:
            try:
                self.qmp.close()
            except Exception:
                pass
            self.qmp = None
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
        if self.ser:
            try:
                self.ser.close()
            except OSError:
                pass
        if self.err:
            try:
                self.err.close()
            except OSError:
                pass
        shutil.rmtree(self.dir, ignore_errors=True)


class Checks:
    def __init__(self):
        self.items = []

    def check(self, name, ok, detail=""):
        self.items.append({"name": name, "ok": bool(ok), "detail": detail})
        log(("  PASS  " if ok else "  FAIL  ") + name + (("  " + detail) if detail else ""))
        return ok

    def failures(self):
        return sum(1 for x in self.items if not x["ok"])


def parse_exit(text):
    m = re.search(r"(?:linux|run): pid \d+ exited \((-?\d+)\)", text)
    return int(m.group(1)) if m else None


ANSI_RE = re.compile(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)|[@-_])")


def strip_ansi(text):
    return ANSI_RE.sub("", text)


def ppm_stats(path):
    with open(path, "rb") as fh:
        data = fh.read()
    if not data.startswith(b"P6"):
        raise Fail(f"{path}: not a P6 PPM")
    pos = 2
    fields = []
    while len(fields) < 3:
        while pos < len(data) and data[pos:pos + 1] in b" \t\r\n":
            pos += 1
        if data[pos:pos + 1] == b"#":
            while pos < len(data) and data[pos:pos + 1] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while pos < len(data) and data[pos:pos + 1] not in b" \t\r\n":
            pos += 1
        fields.append(int(data[start:pos]))
    pos += 1
    w, h, mx = fields
    if mx != 255 or w <= 0 or h <= 0:
        raise Fail(f"{path}: bad PPM header {w}x{h} max={mx}")
    payload = data[pos:]
    if len(payload) != w * h * 3:
        raise Fail(f"{path}: raster {len(payload)} != {w * h * 3}")
    colors = set()
    nonbg = 0
    bg = payload[:3]
    total = 0
    for i in range(0, len(payload), 3):
        px = payload[i:i + 3]
        colors.add(px)
        if px != bg:
            nonbg += 1
        total += 1
    return {"path": path, "width": w, "height": h, "colors": len(colors),
            "nonbg": nonbg, "total": total,
            "frac": nonbg / total if total else 0.0}


def save_png(ppm, png):
    try:
        from PIL import Image
        Image.open(ppm).save(png)
        return True
    except Exception:
        return False


def run_firmware(firmware, a, boot, fs, native, scratch, args, result, checks):
    q = None
    try:
        q = Qemu(boot, fs, native, scratch, firmware=firmware, mem=2048)
        q.start()
        boot_timeout = (420 if firmware == "uefi" else 300) * SCALE
        if not q.read_until(PROMPT, boot_timeout):
            checks.check(f"{firmware} guest boot", False, "no shell prompt")
            raise Fail(f"{firmware} guest did not reach the shell")
        text = q.buf.decode("utf-8", "replace")
        checks.check(f"{firmware} guest boot", "FerrumOS" in text, "")
        q.buf = b""

        def cmd(name, text, timeout, markers, exit_codes=None, required=False):
            timeout = float(timeout) * SCALE
            try:
                ok, out = q.run(text, timeout)
            except Fail as exc:
                checks.check(name, False, str(exc))
                result["commands"].append({"firmware": firmware, "name": name,
                                           "cmd": text, "returned": False,
                                           "exit": None, "markers": markers,
                                           "tail": ""})
                if required:
                    raise
                return ""
            code = parse_exit(out)
            # The per-character echo reader can lose a prompt race on a long
            # command even though the complete prompt is in the captured
            # output.  Treat a visible shell prompt as completion; markers and
            # the exit code still have to match.  Markers are checked against
            # both the raw stream and an ANSI-stripped copy because the
            # Ink-based local commands emit cursor/style sequences under a PTY.
            plain = strip_ansi(out)
            passed = (ok or PROMPT.decode() in out) and all(
                m in out or m in plain for m in markers)
            if exit_codes is not None:
                passed = passed and code in exit_codes
            checks.check(name, passed,
                         f"exit={code}" + ("" if passed else f" tail={out[-600:]!r}"))
            result["commands"].append({"firmware": firmware, "name": name,
                                       "cmd": text, "returned": ok, "exit": code,
                                       "markers": markers,
                                       "marker_hits": [m for m in markers if m in out],
                                       "tail": out[-3000:]})
            return out

        for name, text in (
            ("mkdir mounts", "run /bin/mkdir -p /disk /native /work"),
            ("mount runtime", "mount ffs2 ahci1 /disk ro"),
            ("mount native", "mount ffs2 ahci2 /native ro"),
            ("mount work", "mount ffs2 ahci3 /work rw"),
            ("mkdir home", "run /bin/mkdir -p /work/home /work/home-fresh"),
            # Ubuntu's staged OpenSSL still probes its compiled default
            # certificate directory even when SSL_CERT_FILE/DIR are set.  Put
            # the public bundle where that default looks on the writable
            # initrd root as well as in the runtime volume layout.
            ("root cert dir", "run /bin/mkdir -p /usr/lib/ssl/certs"),
            ("root cert bundle",
             "run /bin/cp /disk/etc/ssl/certs/ca-certificates.crt "
             "/usr/lib/ssl/certs/ca-certificates.crt"),
        ):
            cmd(name, text, 180, [], required=True)
        cmd("root cert verify", "run /bin/ls /usr/lib/ssl/certs", 120,
            ["ca-certificates.crt"], [0], required=True)

        # Node 22 and the Linux ABI runtime.
        cmd("Node 22 version", "linux /disk/bin/dash /disk/cli/bin/node --version",
            900, ["v22.21.1"], [0], required=True)
        cmd("Node 22 version probe",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/version_probe.js",
            900, ["CLI-NODE22-OK version=v22.21.1"], [0])
        cmd("Node 22 async fs + event loop",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/async_probe.js",
            900, ["ASYNC-OK"], [0])
        cmd("Node 22 DNS/HTTP/HTTPS",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/node_probe.mjs",
            1200, ["CLI-NODE-OK", "CLI-DNS-OK", "CLI-HTTP-OK 200 CLI-AGENTS-HTTP-OK",
                   "CLI-HTTPS-OK 200 CLI-AGENTS-HTTPS-OK", "CLI-HOME-OK"], [0])

        # git + ripgrep, direct and through the Node toolchain.
        cmd("ripgrep version", "linux /disk/cli/bin/rg --version", 180,
            ["ripgrep 16.0.0"], [0])
        cmd("git version",
            "linux /disk/bin/dash /disk/cli/bin/git --version", 180,
            ["git version 2.43.0"], [0])
        cmd("git + ripgrep probe",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/git_probe.mjs",
            900, ["CLI-GIT-OK", "CLI-RG-OK", "CLI-GIT-RESULT PASS"], [0])

        # Claude Code's real Node/npm entry point.
        cmd("Claude Code version",
            "linux /disk/bin/dash /disk/cli/bin/claude --version", 900,
            ["2.1.112 (Claude Code)"], [0])
        cmd("Claude Code help",
            "linux /disk/bin/dash /disk/cli/bin/claude --help", 900,
            ["Usage: claude"], [0])
        cmd("Claude Code auth status",
            "linux /disk/bin/dash /disk/cli/bin/claude auth status", 900,
            ['"loggedIn": false', '"authMethod": "none"'],
            [0, 1])
        # The claude-tui wrapper seeds /work/home/.claude.json and a user agent;
        # `agents` proves the CLI read that config.  Run it on a real PTY: the
        # CLI's Ink output is only reliable when stdin/stdout are a terminal.
        cmd("agent config file", "run /bin/ls /work/home/.claude/agents", 120,
            ["ferrum-probe.md"], [0])
        # The npm package's own ripgrep is what `claude agents` uses to scan
        # the user agent directory, and the CLI aborts that scan after 3 s.
        # Under TCG the first cold exec + FFS2 walk can miss that window, so
        # run the exact scan once as a page-cache/process warm-up.
        cmd("Claude bundled ripgrep",
            "linux /disk/cli/claude/vendor/ripgrep/x64-linux/rg --version",
            300, ["ripgrep"], [0])
        cmd("Claude agent scan warm-up",
            "linux /disk/cli/claude/vendor/ripgrep/x64-linux/rg --files "
            "--hidden --follow --no-ignore --glob '*.md' "
            "/work/home/.claude/agents", 300, ["ferrum-probe.md"], [0])
        agent_cmd = ("linux /disk/bin/runlimit2 900 /disk/bin/ptyrun "
                     "/disk/bin/dash /disk/cli/bin/claude-tui agents")
        ok, out = q.run(agent_cmd, 1200 * SCALE)
        plain = strip_ansi(out)
        code = parse_exit(out)
        hit = "ferrum-probe" in out or "ferrum-probe" in plain
        if not hit:
            # The first cold `agents` scan can miss the user directory under
            # TCG while the bundled ripgrep is still warming; record it and
            # retry once, but only the retry can make the check pass.
            result["commands"].append({"firmware": firmware, "name":
                                       "Claude Code config discovery attempt 1",
                                       "cmd": agent_cmd, "returned": ok,
                                       "exit": code, "markers": ["ferrum-probe"],
                                       "marker_hits": [], "tail": out[-3000:]})
            ok, out = q.run(agent_cmd, 1200 * SCALE)
            plain = strip_ansi(out)
            code = parse_exit(out)
            hit = "ferrum-probe" in out or "ferrum-probe" in plain
        checks.check("Claude Code config discovery", hit and code == 0,
                     f"exit={code}" + ("" if hit else " no ferrum-probe"))
        result["commands"].append({"firmware": firmware, "name":
                                   "Claude Code config discovery",
                                   "cmd": agent_cmd, "returned": ok,
                                   "exit": code, "markers": ["ferrum-probe"],
                                   "marker_hits": ["ferrum-probe"] if hit else [],
                                   "tail": out[-3000:]})
        cmd("Claude config file probe",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/check_config.mjs",
            300, ["CLI-CONFIG-OK"], [0])

        # A real HTTPS request with an invalid test key.  The local endpoint
        # returns HTTP 400 with a marker body; no model response is invented.
        cmd("Claude local HTTPS request",
            "linux /disk/bin/dash /disk/cli/bin/claude-local hi",
            900, ["API Error: 400", "CLI-AGENTS-PROBE"], [1, 2])

        # Upstream native Bun binaries: exact loader rejection.
        for label, path, pin in (
            ("OpenCode native 2.4.3", "/native/opencode", a.pins["opencode"]),
            ("Claude Code native 2.1.332", "/native/claude", a.pins["claude_native"]),
        ):
            ok, out = q.run(f"linux {path} --version", 600 * SCALE)
            hit = "exceeds MAX_EXEC_IMAGE" in out
            checks.check(f"{label} rejected by MAX_EXEC_IMAGE", hit,
                         out.strip().splitlines()[-1] if out.strip() else "no output")
            result["commands"].append({"firmware": firmware, "name": label + " native",
                                       "cmd": f"linux {path} --version",
                                       "returned": ok, "exit": parse_exit(out),
                                       "markers": ["exceeds MAX_EXEC_IMAGE"],
                                       "marker_hits": ["exceeds MAX_EXEC_IMAGE"] if hit else [],
                                       "tail": out[-1500:]})
            if hit:
                result["blocked"].append({
                    "kind": "native-bun", "known": True, "name": label,
                    "path": path,
                    "pins_sha256": pin.get("binary_sha256"),
                    "reasons": ["Bun ET_EXEC at 0x200000, 275/384 MiB; "
                                "MAX_EXEC_IMAGE=128 MiB and no KPTI shared-entry "
                                "trampoline"]})
            else:
                result["blocked"].append({
                    "kind": "native-bun", "known": False, "name": label,
                    "path": path,
                    "reasons": ["unexpected loader output; expected the "
                                "MAX_EXEC_IMAGE rejection"]})

        # Real PTY session + QMP pixels.  An unauthenticated Claude Code
        # renders its first-run welcome/login TUI; ptycli relays it to the
        # console, proves raw-mode setup/restore, and prints CLI-PTY-READY
        # when the screen is painted.  No model call is made.
        shot = os.path.join(BUILD, f"cli-agents-{firmware}-tui.ppm")
        # The helpers live on the runtime FFS2 volume (/disk/bin), not in the
        # initrd.  `send` waits for each echoed byte, unlike the paced burst
        # path that silently truncated this long line under TCG.
        q.run("clear", 60)
        q.buf = b""
        q.send("linux /disk/bin/runlimit2 480 /disk/bin/ptycli "
               "/disk/bin/dash /disk/cli/bin/claude-fresh")
        ready = q.read_until(rb"CLI-PTY-READY", 900 * SCALE)
        checks.check(f"{firmware} Claude TUI ready", ready,
                     "" if ready else "no CLI-PTY-READY; tail="
                     f"{q.buf[-400:]!r}")
        if ready:
            try:
                q.qmp.screendump(shot)
                st = ppm_stats(shot)
                checks.check(f"{firmware} QMP TUI pixels", st["colors"] >= 2 and st["frac"] >= 0.005,
                             f"{st['width']}x{st['height']} colors={st['colors']} "
                             f"nonbg={st['frac']*100:.2f}%")
                png = shot[:-4] + ".png"
                if save_png(shot, png):
                    result.setdefault("screenshots", []).append(png)
            except Fail as exc:
                checks.check(f"{firmware} QMP TUI pixels", False, str(exc))
        q.read_until(re.escape(PROMPT), 600 * SCALE)
        q.buf = b""
        out = cmd("PTY transcript", "cat /tmp/ptycli.out", 180,
                  ["CLI-PTY-RESULT PASS", "RAW icanon=0 echo=0",
                   "SCREEN text ready", "RESTORED icanon=1 echo=1"], None)
        checks.check("PTY raw/restore evidence",
                     "CLI-PTY-OK RAW" in out and "CLI-PTY-OK RESTORED" in out, "")
        low = out.lower()
        checks.check("onboarding/welcome screen",
                     "welcome" in low or "trust" in low or "safety" in low, "")

        result["server"] = list(Handler.records)
        for kind, path, status in (("http", "/cli-probe", 200),
                                   ("https", "/cli-probe", 200),
                                   ("https", "/v1/messages?beta=true", 400)):
            hit = any(r["kind"] == kind and r["path"] == path and r["status"] == status
                      for r in Handler.records)
            checks.check(f"local {kind.upper()} {path}", hit,
                         "" if hit else "request not observed")
        tls = [r for r in Handler.records if r["kind"] == "https"]
        checks.check("local HTTPS negotiated TLS + ALPN", bool(tls) and all(
            r["tls_version"] and r["alpn"] == "http/1.1" for r in tls),
            f"{len(tls)} request(s)")

        return checks
    finally:
        if q:
            q.stop()


def main(argv=None):
    started = time.time()
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--no-boot", action="store_true")
    ap.add_argument("--strict", action="store_true")
    ap.add_argument("--rebuild-image", action="store_true")
    ap.add_argument("--firmware", choices=("bios", "uefi", "both"), default="both")
    ap.add_argument("--timeout", type=float, default=300)
    args = ap.parse_args(argv)
    os.makedirs(CACHE, exist_ok=True)
    all_checks = Checks()
    result = {"generated": datetime.datetime.now(datetime.timezone.utc).isoformat(),
              "kind": "cli-agents", "firmware": args.firmware,
              "machine": "q35", "artifacts": {}, "preflight": [],
              "images": {}, "commands": [], "server": [], "checks": [],
              "blocked": [], "result": "FAIL"}
    try:
        a = artifacts.Artifacts().fetch()
        result["artifacts"] = {
            "opencode": a.pins["opencode"]["version"],
            "claude_native": a.pins["claude_native"]["version"],
            "claude_js": a.pins["claude_js"]["version"],
            "node22": a.pins["node22"]["version"],
            "git": a.pins["git"]["version"],
            "ripgrep": a.pins["ripgrep"]["version"],
            "glibc": a.paths["glibc_version"],
        }
        pf = [preflight.classify(a.paths["opencode"]),
              preflight.classify(a.paths["claude_native"]),
              preflight.classify(a.paths["node22"]),
              preflight.classify(a.paths["node22_libnode"]),
              preflight.classify(a.paths["ripgrep"])]
        result["preflight"] = pf
        for item in pf:
            if item["verdict"] == "BLOCKED":
                result["blocked"].append({"kind": "preflight", "known": True, **item})
                log(f"  BLOCK  {item['name']}: {'; '.join(item['reasons'])}")
            else:
                all_checks.check(f"preflight {item['name']} loadable", True,
                                 item.get("placement", ""))
        if args.no_boot:
            result["result"] = "NO-BOOT"
            return finish(result, all_checks, args)

        extras = build_guest_bins()
        boot = boot_image()
        fs = data_image(a, extras, rebuild=args.rebuild_image)
        native = native_image(a, rebuild=args.rebuild_image)
        scratch = scratch_image()
        result["images"] = {"boot": boot, "runtime": fs, "native": native,
                            "scratch": scratch,
                            "runtime_mb": IMAGE_MB, "native_mb": NATIVE_MB,
                            "scratch_mb": SCRATCH_MB, "boot_mb": BOOT_MB}
        ca_pem, cert_pem, cert_key = make_test_pki()
        inject_ca(fs, ca_pem, a.paths["ca"])
        inject_probe_ports(fs)
        httpd, httpsd = start_servers(cert_pem, cert_key)
        try:
            modes = ["bios", "uefi"] if args.firmware == "both" else [args.firmware]
            for mode in modes:
                log(f"== cli-agents: {mode.upper()} ==")
                mode_started = time.time()
                run_firmware(mode, a, boot, fs, native, scratch, args, result,
                             all_checks)
                result.setdefault("timings", {})[mode] = round(
                    time.time() - mode_started, 1)
        finally:
            for s in (httpd, httpsd):
                try:
                    s.shutdown(); s.server_close()
                except Exception:
                    pass

        if result["blocked"]:
            # Both firmware lanes re-record the same native-Bun blockers.
            seen = set()
            unique = []
            for b in result["blocked"]:
                key = (b.get("kind"), b.get("name"), b.get("path"))
                if key in seen:
                    continue
                seen.add(key)
                unique.append(b)
            result["blocked"] = unique
            log("cli-agents: BLOCKED (recorded, not claimed):")
            for b in result["blocked"]:
                log(f"  - {b.get('name', b.get('kind'))}: {'; '.join(b.get('reasons', []))}")
        unknown = [b for b in result["blocked"] if not b.get("known")]
        result["result"] = ("PASS-WITH-KNOWN-BLOCKERS" if result["blocked"] else "PASS")
        if all_checks.failures():
            result["result"] = "FAIL"
        result.setdefault("timings", {})["total"] = round(time.time() - started, 1)
        return finish(result, all_checks, args, unknown)
    except Fail as exc:
        all_checks.check("gate setup/run", False, str(exc))
        result["result"] = "FAIL"
        result["error"] = str(exc)
        return finish(result, all_checks, args)


def finish(result, checks, args, unknown=None):
    result["checks"] = checks.items
    result["server"] = list(Handler.records)
    out = os.path.join(BUILD, "cli-agents-result.json")
    os.makedirs(BUILD, exist_ok=True)
    with open(out, "w") as fh:
        json.dump(result, fh, indent=2)
        fh.write("\n")
    state = "PASS" if checks.failures() == 0 else "FAIL"
    log(f"cli-agents: {result['result']} ({state}, {len(checks.items)} checks, "
        f"{checks.failures()} failed)")
    log(f"cli-agents: result JSON {out}")
    if args.strict and unknown:
        return 1
    return 0 if checks.failures() == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
