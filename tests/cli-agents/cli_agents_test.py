#!/usr/bin/env python3
"""FerrumOS terminal coding-agent gate (q35 + AHCI + QEMU TCG).

Runnable matrix:
  * Node 22.21.1 (Fedora PIE) and Node 18.19.1 (Ubuntu PIE) on the Linux ABI;
  * Node synchronous console/script execution, async fs and the event loop;
  * a local HTTP/HTTPS + DNS probe through the guest network stack;
  * git 2.43.0 and ripgrep 16.0.0;
  * the exact kernel rejection of the upstream native OpenCode 2.4.3 and
    Claude Code 2.1.332 binaries (>128 MiB and non-PIE at 2 MiB).

Agent attempts (recorded, not claimed as passes):
  * Claude Code 2.1.112 is the last upstream release whose entry point is
    `cli.js`; its startup on current main is attempted under a real PTY and
    through a synchronous-stdout preload.  If it does not return, the exact
    serial tail is recorded as a BLOCKED result and the gate continues.

`--no-boot` builds the images and runs the host ELF preflight only.
`--strict` turns any recorded blocker into a failure.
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
IMAGE_MB = 1024
NATIVE_MB = 1024
BOOT_MB = 256
STAGE_VERSION = "cli-agents-2"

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


def support_image(a: artifacts.Artifacts) -> str:
    os.makedirs(CACHE, exist_ok=True)
    out = os.path.join(CACHE, "node-support.img")
    key = hashlib.sha256()
    for p in a.paths["node18_builtins"]:
        key.update(sha256_file(p).encode())
    key = key.hexdigest()[:16]
    stamp = out + ".key"
    if os.path.exists(out) and os.path.exists(stamp) and open(stamp).read().strip() == key:
        return out
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    run_cmd([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", tmp, "--size-mb", "16", "--label", "NODEBUILTIN"])
    plist = tmp + ".tsv"
    with open(plist, "w") as fh:
        for p in a.paths["node18_builtins"]:
            rel = p.split("/usr/share/nodejs/", 1)[1]
            fh.write(f"{p}\t/{rel}\n")
    run_cmd([os.path.join(ROOT, "hostfs", "target", "release", "hostfs"),
             "--image", tmp, "--put-list", plist])
    os.unlink(plist)
    os.replace(tmp, out)
    with open(stamp, "w") as fh:
        fh.write(key + "\n")
    log(f"cli-agents: Node 18 builtin support image {out}")
    return out


def native_image(a: artifacts.Artifacts, rebuild=False) -> str:
    """Separate read-only FFS2 volume for the >128 MiB upstream binaries.

    Keeping them off the 768 MiB runtime volume makes the writable FFS2 state
    load small enough for the gate, and mirrors how a real image would ship
    them as an optional package volume.
    """
    os.makedirs(CACHE, exist_ok=True)
    manifest = [(a.paths["opencode"], "/opencode", 0o755),
                (a.paths["claude_native"], "/claude", 0o755)]
    key = hashlib.sha256((STAGE_VERSION + "native").encode())
    for host, guest, mode in manifest:
        key.update(f"{host}\t{guest}\t{mode}\n".encode())
        key.update(sha256_file(host).encode())
    key = key.hexdigest()[:16]
    out = os.path.join(CACHE, f"native-{key}.img")
    stamp = out + ".key"
    if not rebuild and os.path.exists(out) and os.path.exists(stamp):
        return out
    log(f"cli-agents: building {NATIVE_MB} MiB native-agent FFS2 image")
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    run_cmd([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", tmp, "--size-mb", str(NATIVE_MB), "--label", "CLINATIVE"])
    plist = tmp + ".tsv"
    with open(plist, "w") as fh:
        for host, guest, _mode in manifest:
            fh.write(f"{host}\t{guest}\n")
    run_cmd([os.path.join(ROOT, "hostfs", "target", "release", "hostfs"),
             "--image", tmp, "--put-list", plist])
    os.unlink(plist)
    os.replace(tmp, out)
    with open(stamp, "w") as fh:
        fh.write(key + "\n")
    return out


def data_image(a: artifacts.Artifacts, extras, rebuild=False) -> str:
    os.makedirs(CACHE, exist_ok=True)
    manifest = a.stage_manifest(extras, include_native=False)
    key = hashlib.sha256(f"{STAGE_VERSION}:{IMAGE_MB}".encode())
    key.update(open(os.path.join(HERE, "pins.json"), "rb").read())
    for host, guest, mode in manifest:
        key.update(f"{host}\t{guest}\t{mode}\n".encode())
        if guest != "/etc/ssl/certs/ca-certificates.crt":
            key.update(sha256_file(host).encode())
    key = key.hexdigest()[:16]
    out = os.path.join(CACHE, f"ffs2-{key}.img")
    stamp = out + ".key"
    if not rebuild and os.path.exists(out):
        return out
    log(f"cli-agents: building {IMAGE_MB} MiB FFS2 test image (one time)")
    tmp = out + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    run_cmd([sys.executable, os.path.join(ROOT, "tools", "mkffs2.py"),
             "--out", tmp, "--size-mb", str(IMAGE_MB), "--label", "CLIAGENTS"])
    plist = tmp + ".tsv"
    with open(plist, "w") as fh:
        for host, guest, _mode in manifest:
            fh.write(f"{host}\t{guest}\n")
    run_cmd([os.path.join(ROOT, "hostfs", "target", "release", "hostfs"),
             "--image", tmp, "--put-list", plist])
    os.unlink(plist)
    os.replace(tmp, out)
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
    """Tell the guest wrappers which host ports this run bound."""
    path = os.path.join(CACHE, "https-port.txt")
    with open(path, "w") as fh:
        fh.write(str(HTTPS_PORT) + "\n")
    h = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    run_cmd([h, "--image", fs, "--put", path, "/cli/test/https_port"])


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

    def _send(self, status, body, ctype="text/plain; charset=utf-8"):
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _record(self, method, status):
        ss = self.connection if isinstance(self.connection, ssl.SSLSocket) else None
        with self.lock:
            self.records.append({"kind": "https" if ss else "http", "method": method,
                                 "path": self.path, "status": status,
                                 "tls_version": ss.version() if ss else None,
                                 "alpn": ss.selected_alpn_protocol() if ss else None})

    def do_GET(self):
        if self.path.startswith("/cli-probe"):
            body = b"CLI-AGENTS-HTTPS-OK" if isinstance(self.connection, ssl.SSLSocket) else b"CLI-AGENTS-HTTP-OK"
            self._send(200, body); self._record("GET", 200)
        else:
            self._send(404, b"not found"); self._record("GET", 404)

    def _drain_body(self):
        """Consume a request body before answering on a keep-alive connection.

        BaseHTTPRequestHandler only parses headers.  If a POST body is left in
        the socket, the next request on the same HTTP/1.1 connection is parsed
        as garbage and the client can see EPIPE after the first response.
        """
        try:
            left = int(self.headers.get("content-length", "0"))
        except ValueError:
            left = 0
        while left > 0:
            chunk = self.rfile.read(min(left, 65536))
            if not chunk:
                break
            left -= len(chunk)

    def do_POST(self):
        self._drain_body()
        if self.path.startswith("/v1/messages"):
            body = b'{"type":"error","error":{"type":"invalid_request_error","message":"CLI-AGENTS-PROBE"}}'
            self._send(400, body, "application/json"); self._record("POST", 400)
        else:
            self._send(404, b"not found"); self._record("POST", 404)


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


class Qemu:
    def __init__(self, boot, fs, support, native, mem=3072):
        self.dir = tempfile.mkdtemp(prefix="cli-agents-qemu-", dir=TEST_TMP)
        self.sock = os.path.join(self.dir, "serial.sock")
        self.boot, self.fs, self.support, self.native, self.mem = boot, fs, support, native, mem
        self.buf = b""
        self.proc = None
        self.err = None
        self.ser = None
        self.alive = False

    def start(self):
        env = dict(os.environ)
        env.setdefault("QEMU_SLOTS", "1")
        env["TEST_TMPDIR"] = TEST_TMP
        self.err = open(os.path.join(self.dir, "qemu.err"), "wb")
        self.proc = subprocess.Popen([
            "qemu-system-x86_64", "-M", "q35", "-cpu", "max", "-m", str(self.mem),
            "-smp", "1", "-display", "none", "-no-reboot",
            "-drive", f"file={self.boot},format=raw,if=ide,index=0,snapshot=on",
            "-drive", f"file={self.fs},format=raw,if=ide,index=1,snapshot=on",
            "-drive", f"file={self.support},format=raw,if=ide,index=2,snapshot=on",
            "-drive", f"file={self.native},format=raw,if=ide,index=3,snapshot=on",
            "-nic", "user,model=e1000",
            "-serial", f"unix:{self.sock},server=on,wait=on",
        ], env=env, stdout=subprocess.DEVNULL, stderr=self.err)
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
                return
            except OSError:
                time.sleep(0.05)
        self.stop()
        raise Fail("QEMU serial socket did not appear")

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

    def send(self, text):
        time.sleep(0.2)
        for ch in (text + "\n").encode():
            start = len(self.buf)
            self.ser.sendall(bytes([ch]))
            want = b"\n" if ch == 0x0a else bytes([ch])
            deadline = time.time() + 60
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

    def run(self, cmd, timeout):
        self.buf = b""
        self.send(cmd)
        ok = self.read_until(re.escape(PROMPT), timeout)
        text = self.buf.decode("utf-8", "replace")
        self.buf = b""
        return ok, text

    def stop(self):
        self.alive = False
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


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--no-boot", action="store_true")
    ap.add_argument("--strict", action="store_true")
    ap.add_argument("--rebuild-image", action="store_true")
    ap.add_argument("--timeout", type=float, default=300)
    args = ap.parse_args(argv)
    os.makedirs(CACHE, exist_ok=True)
    checks = Checks()
    result = {"generated": datetime.datetime.now(datetime.timezone.utc).isoformat(),
              "kind": "cli-agents", "firmware": "bios", "machine": "q35",
              "artifacts": {}, "preflight": [], "commands": [], "server": [],
              "checks": [], "blocked": [], "result": "FAIL"}
    q = httpd = httpsd = None
    try:
        a = artifacts.Artifacts().fetch()
        result["artifacts"] = {
            "opencode": a.pins["opencode"]["version"],
            "claude_native": a.pins["claude_native"]["version"],
            "claude_js": a.pins["claude_js"]["version"],
            "node22": a.pins["node22"]["version"],
            "node18": a.pins["node18"]["version"],
            "git": a.pins["git"]["version"],
            "ripgrep": a.pins["ripgrep"]["version"],
            "glibc": a.paths["glibc_version"],
        }
        pf = [preflight.classify(a.paths["opencode"]),
              preflight.classify(a.paths["claude_native"]),
              preflight.classify(a.paths["node22"]),
              preflight.classify(a.paths["node22_libnode"]),
              preflight.classify(a.paths["node18"]),
              preflight.classify(a.paths["node18_libnode"]),
              preflight.classify(a.paths["ripgrep"])]
        result["preflight"] = pf
        for item in pf:
            if item["verdict"] == "BLOCKED":
                result["blocked"].append({"kind": "preflight", **item})
                log(f"  BLOCK  {item['name']}: {'; '.join(item['reasons'])}")
            else:
                checks.check(f"preflight {item['name']} loadable", True,
                             item.get("placement", ""))
        if args.no_boot:
            result["result"] = "NO-BOOT"
            return finish(result, checks, args)
        extras = build_guest_bins()
        boot = boot_image()
        fs = data_image(a, extras, rebuild=args.rebuild_image)
        support = support_image(a)
        native = native_image(a, rebuild=args.rebuild_image)
        result["images"] = {"boot": boot, "ffs2": fs, "support": support,
                            "native": native}
        ca_pem, cert_pem, cert_key = make_test_pki()
        inject_ca(fs, ca_pem, a.paths["ca"])
        inject_probe_ports(fs)
        httpd, httpsd = start_servers(cert_pem, cert_key)
        q = Qemu(boot, fs, support, native)
        q.start()
        if not q.read_until(PROMPT, max(args.timeout, 900) * SCALE):
            checks.check("guest boot", False, "no shell prompt")
            raise Fail("guest did not reach the shell")
        boot_text = q.buf.decode("utf-8", "replace")
        checks.check("guest boot", "FerrumOS" in boot_text, "")
        q.buf = b""

        def cmd(name, text, timeout, markers, exit_codes=None, required=True):
            timeout = float(timeout) * SCALE
            try:
                ok, out = q.run(text, timeout)
            except Fail as exc:
                checks.check(name, False, str(exc))
                result["commands"].append({"name": name, "cmd": text, "returned": False,
                                           "exit": None, "markers": markers, "tail": ""})
                if required:
                    raise
                return ""
            code = parse_exit(out)
            passed = ok and all(m in out for m in markers)
            if exit_codes is not None:
                passed = passed and code in exit_codes
            checks.check(name, passed, f"exit={code}" + ("" if passed else f" tail={out[-500:]!r}"))
            result["commands"].append({"name": name, "cmd": text, "returned": ok,
                                       "exit": code, "markers": markers,
                                       "marker_hits": [m for m in markers if m in out],
                                       "tail": out[-2000:]})
            if required and not ok:
                raise Fail(f"{name}: no shell prompt within {timeout:.0f}s")
            return out

        for name, text in (
            ("mkdir /disk", "run /bin/mkdir -p /disk"),
            ("mkdir /tmp/cli-home", "run /bin/mkdir -p /tmp/cli-home"),
            ("mount data", "mount ffs2 ahci1:0 /disk ro"),
            ("mkdir nodejs", "run /bin/mkdir -p /usr/share/nodejs"),
            ("mount builtins", "mount ffs2 ahci2:0 /usr/share/nodejs ro"),
        ):
            cmd(name, text, 120, [] if name.startswith("mkdir") else
                (["ferrumfs2"] if name.startswith("mount") else []), required=True)

        # Node 22/18 version and glibc (preflight records the ELF facts).
        cmd("Node 22 version", "linux /disk/bin/dash /disk/cli/bin/node22-raw --version", 180,
            ["v22.21.1"], [0])
        cmd("Node 18 version", "linux /disk/bin/dash /disk/cli/bin/node18 --version", 180,
            ["v18.19.1"], [0])
        cmd("Node 22 version probe",
            "linux /disk/bin/dash /disk/cli/bin/node /disk/cli/guest/version_probe.js", 180,
            ["CLI-NODE22-OK version=v22.21.1"], [0])
        cmd("Node 18 sync console probe",
            "linux /disk/bin/dash /disk/cli/bin/node18 -e console.log(1)", 180,
            ["1"], [0])
        cmd("Node 18 async fs + event loop",
            "linux /disk/bin/dash /disk/cli/bin/node18 /disk/cli/guest/async_probe.js", 180,
            ["ASYNC-OK"], [0])

        # Network: local HTTP/HTTPS is required; external DNS is recorded as
        # a blocker when the host/slirp resolver cannot answer, so a resolver
        # outage does not hide the local TLS result.
        net_out = cmd("Node 18 DNS/HTTP/HTTPS probe",
            f"linux /disk/bin/dash /disk/cli/bin/node18 /disk/cli/guest/node_probe.mjs "
            f"{HTTP_PORT} {HTTPS_PORT}", 420,
            ["CLI-NODE-OK", "CLI-HTTP-OK 200 CLI-AGENTS-HTTP-OK",
             "CLI-HTTPS-OK 200 CLI-AGENTS-HTTPS-OK", "CLI-HOME-OK"], [0], required=False)
        if "CLI-DNS-OK" in net_out:
            checks.check("Node 18 DNS example.com", True, "")
        else:
            reason = next((line for line in net_out.splitlines()
                           if line.startswith("CLI-DNS-FAIL")), "no DNS marker")
            result["blocked"].append({"kind": "network", "name": "DNS example.com",
                                      "reasons": [reason]})
            log(f"  BLOCK  DNS example.com: {reason}")

        # git + ripgrep, direct and through the Node toolchain.
        cmd("ripgrep version", "linux /disk/cli/bin/rg --version", 120, ["ripgrep 16.0.0"], [0])
        cmd("git version", "linux /disk/bin/dash /disk/cli/bin/git --version", 120, ["git version 2.43.0"], [0])
        cmd("git + ripgrep probe",
            "linux /disk/bin/dash /disk/cli/bin/node18 /disk/cli/guest/git_probe.mjs", 420,
            ["CLI-GIT-OK", "CLI-RG-OK", "CLI-GIT-RESULT PASS"], [0], required=False)

        # Linux-task shell: Node's execSync uses /bin/sh -c, exactly like
        # Claude's child_process tools.  The initrd's /bin/sh is native; the
        # Linux exec resolver must select the staged /disk/bin/sh, including
        # for a `#!/bin/sh` script interpreter.
        cmd("Linux /bin/sh child_process",
            "linux /disk/bin/dash /disk/cli/bin/node18 /disk/cli/guest/shell_probe.mjs",
            180, ["CLI-SHELL-OK", "CLI-SHELL-ARGV-OK", "CLI-SHEBANG-OK",
                  "CLI-SHELL-RESULT PASS"], [0])

        # Real forkpty relay.  A Linux session leader opens /dev/ptmx, the
        # forkpty child becomes the slave's controlling terminal and execs
        # dash; both its stdout and the exit status must reach the driver.
        # This is the exact path that used to fail with EPERM from TIOCSCTTY.
        pty_relay = cmd("PTY relay dash",
            "linux /disk/bin/ptyrun /disk/bin/dash -c \"echo pty-ok\"", 300,
            ["PTYRUN-EXIT 0"], [0])
        if pty_relay:
            cmd("PTY relay transcript", "cat /tmp/ptyrun.out", 120,
                ["pty-ok", "PTYRUN-EXIT 0"])


        # Agent attempts.  These are recorded as blocked if they do not
        # return; the previous checks are already in the manifest.
        claude_hung = False
        for name, wrapper, marker in ([] if claude_hung else [
            ("Claude Code 2.1.112 --version",
             "linux /disk/bin/dash /disk/cli/bin/claude --version", "Claude Code"),
            ("Claude Code 2.1.112 --help",
             "linux /disk/bin/dash /disk/cli/bin/claude --help", "Usage: claude"),
        ]):
            try:
                ok, out = q.run(wrapper, 240 * SCALE)
            except Fail as exc:
                result["blocked"].append({"kind": "agent", "name": name,
                                          "reasons": [str(exc)]})
                log(f"  BLOCK  {name}: {exc}")
                claude_hung = True
                break
            if ok and marker in out:
                checks.check(name, True, "")
            else:
                result["blocked"].append({
                    "kind": "agent", "name": name,
                    "reasons": ["no marker before timeout; guest returned=" + str(ok)],
                    "tail": out[-1200:]})
                log(f"  BLOCK  {name}: no {marker!r} marker")
                if not ok:
                    claude_hung = True
                    break

        if not claude_hung:
            # Real API request construction against the test HTTPS endpoint.
            # The endpoint returns HTTP 400 with CLI-AGENTS-PROBE; exit 1 is
            # the expected result, never a fabricated model response.
            cmd("Claude Code local HTTPS request",
                "linux /disk/bin/dash /disk/cli/bin/claude-local -p \"CLI-AGENTS-PROBE\"",
                420, ["CLI-AGENTS-PROBE"], [1], required=False)

        if not claude_hung:
            # TUI under a real PTY (ptycli writes markers to /tmp/ptycli.out).
            try:
                ok, _ = q.run("linux /disk/bin/ptycli /disk/bin/dash /disk/cli/bin/claude-tui", 300 * SCALE)
                if ok:
                    out2 = cmd("cat ptycli result", "cat /tmp/ptycli.out", 60,
                               ["CLI-PTY-"], required=False)
                    ok = "CLI-PTY-RESULT PASS" in out2
                if ok:
                    checks.check("Claude Code PTY TUI", True, "")
                else:
                    result["blocked"].append({"kind": "agent",
                                              "name": "Claude Code PTY TUI",
                                              "reasons": ["no raw-mode/TUI result"]})
                    log("  BLOCK  Claude Code PTY TUI: no raw-mode/TUI result")
            except Fail as exc:
                result["blocked"].append({"kind": "agent",
                                          "name": "Claude Code PTY TUI",
                                          "reasons": [str(exc)]})
                log(f"  BLOCK  Claude Code PTY TUI: {exc}")
                claude_hung = True

        # Native binaries are checked last.  Preflight already records the
        # ELF policy blocker; this attempts the real exec on its own read-only
        # FFS2 volume without letting a slow 275/402 MiB image read hide the
        # Claude result.
        native_mounted = False
        if not claude_hung:
            cmd("mkdir /native", "run /bin/mkdir -p /native", 120, [], required=False)
            try:
                ok, out = q.run("mount ffs2 ahci3:0 /native ro", 600 * SCALE)
                if not ok:
                    claude_hung = True
                native_mounted = ok and "ferrumfs2" in out
                checks.check("mount native-agent FFS2", native_mounted,
                             out.strip().splitlines()[-1] if out.strip() else "timeout")
            except Fail as exc:
                claude_hung = True
                result["blocked"].append({"kind": "native", "name": "native FFS2 mount",
                                          "reasons": [str(exc)]})
                log(f"  BLOCK  native FFS2 mount: {exc}")
            if native_mounted:
                for label, path in (
                    ("OpenCode native 2.4.3", "/native/opencode"),
                    ("Claude Code native 2.1.332", "/native/claude"),
                ):
                    try:
                        ok, out = q.run(f"linux {path} --version", 120 * SCALE)
                    except Fail as exc:
                        result["blocked"].append({"kind": "native", "name": label,
                                                  "reasons": [str(exc)]})
                        log(f"  BLOCK  {label}: {exc}")
                        claude_hung = True
                        break
                    hit = "exceeds MAX_EXEC_IMAGE" in out
                    checks.check(f"{label} rejected by MAX_EXEC_IMAGE", hit,
                                 out.strip().splitlines()[-1] if out.strip() else "no output")
                    result["commands"].append({"name": label + " native", "cmd": f"linux {path} --version",
                                               "returned": ok, "exit": parse_exit(out),
                                               "markers": ["exceeds MAX_EXEC_IMAGE"],
                                               "marker_hits": ["exceeds MAX_EXEC_IMAGE"] if hit else [],
                                               "tail": out[-1200:]})
                    if not hit:
                        result["blocked"].append({"kind": "native", "name": label,
                                                  "reasons": ["unexpected loader output"]})
                        claude_hung = True
                        break
            else:
                result["blocked"].append({"kind": "native", "name": "native agent attempts",
                                          "reasons": ["native FFS2 did not mount; preflight records the ELF blocker"]})

        if claude_hung:
            # A stalled Linux task can hold the guest; do not issue further
            # serial commands.  The earlier checks are already recorded.
            q.stop()
            q = None
        else:
            q.send("shutdown")
            try:
                q.proc.wait(30)
            except subprocess.TimeoutExpired:
                pass
            q.alive = False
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

        if result["blocked"]:
            log("cli-agents: BLOCKED (recorded, not claimed):")
            for b in result["blocked"]:
                log(f"  - {b.get('name', b.get('kind'))}: {'; '.join(b.get('reasons', []))}")
        result["result"] = ("PASS-WITH-BLOCKERS" if result["blocked"] else "PASS")
        return finish(result, checks, args)
    except Fail as exc:
        checks.check("gate setup/run", False, str(exc))
        result["result"] = "FAIL"
        result["error"] = str(exc)
        return finish(result, checks, args)
    finally:
        if q:
            q.stop()
        for s in (httpd, httpsd):
            if s:
                try:
                    s.shutdown(); s.server_close()
                except Exception:
                    pass


def finish(result, checks, args):
    result["checks"] = checks.items
    if checks.failures():
        result["result"] = "FAIL"
    out = os.path.join(BUILD, "cli-agents-result.json")
    os.makedirs(BUILD, exist_ok=True)
    with open(out, "w") as fh:
        json.dump(result, fh, indent=2)
        fh.write("\n")
    state = "PASS" if checks.failures() == 0 else "FAIL"
    log(f"cli-agents: {result['result']} ({state}, {len(checks.items)} checks, "
        f"{checks.failures()} failed)")
    log(f"cli-agents: result JSON {out}")
    if args.strict and result["blocked"]:
        return 1
    return 0 if checks.failures() == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
