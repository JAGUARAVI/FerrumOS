#!/usr/bin/env python3
"""FerrumOS browser HTTPS/TLS end-to-end test (BIOS, QEMU/TCG).

Unlike the HTTP fixture tests, the HTTPS servers here run *inside* FerrumOS as
static Linux-ABI tasks and listen on guest loopback.  QEMU user-net guestfwd
in 8.2 is reliable only for the first connection on a rule, which makes
multi-request HTTPS (redirects, second pages) impractical; the loopback
fixtures give the browser a normal multi-connection server without weakening
any TLS check.  The Linux task is a test fixture only: the native browser,
kernel sockets, rustls client, trust store and verifier are the code under
test.

Proved here:
  * a trusted certificate + IP SAN + TLS 1.3 renders, tlsver=13, secure=1
  * TLS 1.2 is negotiated when the server caps the protocol version
  * Content-Length and chunked responses over TLS
  * an HTTPS redirect to a second HTTPS port is followed
  * an http:// page upgrades through a redirect to HTTPS
  * a certificate for the wrong host name is rejected (NotValidForName)
  * a certificate from an untrusted CA is rejected (UnknownIssuer)
  * an expired certificate is rejected (Expired)
  * a plaintext responder on an https port produces a clean TLS failure
  * an https->http redirect is refused; the plaintext target is never hit
  * a valid HTTPS page still works after every failure (no panic/dead state)

This is NOT an independent security audit.  See docs/BROWSER.md.
"""

from __future__ import annotations

import argparse
import datetime
import ipaddress
import http.server
import os
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import browser_test as bt  # noqa: E402
import img_test as it  # noqa: E402

ROOT = bt.ROOT
BUILD = bt.BUILD
TLS_DIR = os.path.join(ROOT, "third_party", "tls")


def make_ca(cert_path, key_path, cn):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes, serialization
    from cryptography.hazmat.primitives.asymmetric import rsa
    from cryptography.x509.oid import NameOID

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, cn)])
    now = datetime.datetime(2020, 1, 1, tzinfo=datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(name)
        .issuer_name(name)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now)
        .not_valid_after(datetime.datetime(2040, 1, 1, tzinfo=datetime.timezone.utc))
        .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
        .add_extension(
            x509.KeyUsage(
                digital_signature=True, content_commitment=False,
                key_encipherment=False, data_encipherment=False,
                key_agreement=False, key_cert_sign=True, crl_sign=True,
                encipher_only=False, decipher_only=False,
            ),
            critical=True,
        )
        .sign(key, hashes.SHA256())
    )
    _write_cert_key(cert, key, cert_path, key_path)
    return cert, key


def make_cert(cert_path, key_path, ca_cert, ca_key, san,
              not_before=None, not_after=None, cn="ferrum.test"):
    from cryptography import x509
    from cryptography.hazmat.primitives import hashes
    from cryptography.hazmat.primitives.asymmetric import rsa
    from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

    key = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, cn)])
    builder = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(ca_cert.subject)
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(not_before or datetime.datetime(2020, 1, 1, tzinfo=datetime.timezone.utc))
        .not_valid_after(not_after or datetime.datetime(2040, 1, 1, tzinfo=datetime.timezone.utc))
        .add_extension(x509.BasicConstraints(ca=False, path_length=None), critical=True)
        .add_extension(
            x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
        .add_extension(x509.SubjectAlternativeName(san), critical=False)
    )
    cert = builder.sign(ca_key, hashes.SHA256())
    _write_cert_key(cert, key, cert_path, key_path)
    return cert, key


def _write_cert_key(cert, key, cert_path, key_path):
    from cryptography.hazmat.primitives import serialization
    with open(cert_path, "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.PEM))
    with open(key_path, "wb") as f:
        f.write(key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.TraditionalOpenSSL,
            serialization.NoEncryption(),
        ))


def write_der(cert, key, cert_der, key_der):
    """Write the exact DER/PKCS#8 files the in-guest server reads."""
    from cryptography.hazmat.primitives import serialization
    with open(cert_der, "wb") as f:
        f.write(cert.public_bytes(serialization.Encoding.DER))
    with open(key_der, "wb") as f:
        f.write(key.private_bytes(
            serialization.Encoding.DER,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        ))


def build_server():
    """Build the static Linux-ABI HTTPS fixture (cached in build/)."""
    env = dict(os.environ)
    env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
    env["CARGO_TARGET_DIR"] = os.path.join(BUILD, "tls-server-target")
    env["RUSTFLAGS"] = (
        "-C target-feature=+crt-static "
        "-C relocation-model=static "
        "-C link-arg=-no-pie "
        "-C link-arg=-fuse-ld=bfd "
        "-C link-arg=-Wl,-Ttext-segment=0x400000 "
        "-C strip=symbols"
    )
    r = subprocess.run(
        ["cargo", "build", "--release", "--offline", "-p", "tls-server",
         "--target", "x86_64-unknown-linux-gnu"],
        cwd=TLS_DIR, env=env, capture_output=True, text=True)
    if r.returncode != 0:
        raise bt.Fail(f"tls-server build failed:\n{r.stderr[-2000:]}")
    exe = os.path.join(BUILD, "tls-server-target", "x86_64-unknown-linux-gnu",
                       "release", "tls-server")
    if not os.path.exists(exe):
        raise bt.Fail("tls-server build did not produce a binary")
    return exe


def run(args) -> int:
    os.makedirs(BUILD, exist_ok=True)
    log = []
    shots = []
    failures = []
    work = tempfile.mkdtemp(prefix="ferrum-tls-")
    sess = None

    def note(msg):
        print(msg, flush=True)
        log.append(msg)

    def check(cond, msg):
        if cond:
            note(f"  PASS  {msg}")
        else:
            note(f"  FAIL  {msg}")
            failures.append(msg)

    try:
        from cryptography import x509
        from cryptography.hazmat.primitives import hashes, serialization

        def ip_san(addr):
            return x509.IPAddress(ipaddress.IPv4Address(addr))

        def dns_san(name):
            return x509.DNSName(name)

        # --- certificates ---------------------------------------------------
        ca, ca_key = make_ca(os.path.join(work, "ca.pem"),
                             os.path.join(work, "ca.key"),
                             "Ferrum TLS Test CA")
        other, other_key = make_ca(os.path.join(work, "other.pem"),
                                   os.path.join(work, "other.key"),
                                   "Ferrum Untrusted CA")
        ca_der = os.path.join(work, "ca.der")
        with open(ca_der, "wb") as f:
            f.write(ca.public_bytes(serialization.Encoding.DER))

        def leaf(name, ca_cert, ca_priv, san, nb=None, na=None):
            cp = os.path.join(work, name + ".pem")
            kp = os.path.join(work, name + ".key")
            c, k = make_cert(cp, kp, ca_cert, ca_priv, san, nb, na)
            cd = os.path.join(work, name + ".cert.der")
            kd = os.path.join(work, name + ".key.der")
            write_der(c, k, cd, kd)
            return cd, kd

        valid_d = leaf("valid", ca, ca_key,
                       [ip_san("127.0.0.1"), dns_san("localhost")])
        tls12_d = leaf("tls12", ca, ca_key, [ip_san("127.0.0.1")])
        wrong_d = leaf("wrong", ca, ca_key, [dns_san("wrong.example")])
        untrusted_d = leaf("untrusted", other, other_key, [ip_san("127.0.0.1")])
        expired_d = leaf(
            "expired", ca, ca_key, [ip_san("127.0.0.1")],
            nb=datetime.datetime(2019, 1, 1, tzinfo=datetime.timezone.utc),
            na=datetime.datetime(2020, 1, 1, tzinfo=datetime.timezone.utc))
        note(f"certs in {work} (trusted CA DER {os.path.getsize(ca_der)} bytes)")

        # --- host-only SNI probe with the same rustls transport -------------
        # The in-guest fixture is addressed by IP (no SNI).  This probe uses
        # the same ferrum-tls crate with DNS name sni.test and a server that
        # rejects a missing/incorrect SNI extension.
        sni_pem = os.path.join(work, "sni.pem")
        sni_key = os.path.join(work, "sni.key")
        make_cert(sni_pem, sni_key, ca, ca_key, [dns_san("sni.test")])
        seen_sni = []

        class SniHandler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args):
                pass

            def do_GET(self):
                body = b"<html><title>SNI-OK</title><body>sni</body></html>"
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        sni_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), SniHandler)
        sni_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        sni_ctx.load_cert_chain(sni_pem, sni_key)
        sni_ctx.set_alpn_protocols(["http/1.1"])

        def sni_cb(sock, name, ctx):
            seen_sni.append(name)
            if name != "sni.test":
                return ssl.ALERT_DESCRIPTION_UNRECOGNIZED_NAME
            return None

        sni_ctx.sni_callback = sni_cb
        sni_srv.socket = sni_ctx.wrap_socket(sni_srv.socket, server_side=True)
        threading.Thread(target=sni_srv.serve_forever, daemon=True).start()
        sni_port = sni_srv.server_address[1]
        env = dict(os.environ)
        env["PATH"] = os.path.expanduser("~/.cargo/bin") + ":" + env.get("PATH", "")
        env["CARGO_TARGET_DIR"] = os.path.join(BUILD, "tls-probe")
        probe = subprocess.run(
            ["cargo", "run", "--quiet", "--offline", "--release",
             "--features", "std-probe", "--bin", "sni_probe", "--",
             ca_der, "sni.test", f"127.0.0.1:{sni_port}"],
            cwd=TLS_DIR, capture_output=True, text=True, env=env, timeout=300)
        note("SNI probe: " + (probe.stdout.strip() or probe.stderr.strip()[-500:]))
        check(probe.returncode == 0 and "SNI-PROBE-PASS" in probe.stdout,
              "host SNI probe: DNS name sent and verified")
        check(seen_sni and seen_sni[0] == "sni.test",
              "host SNI probe: server observed SNI=sni.test")
        try:
            sni_srv.shutdown()
            sni_srv.server_close()
        except Exception:
            pass

        # --- static in-guest server ----------------------------------------
        server = build_server()
        note(f"tls-server: {server} ({os.path.getsize(server)} bytes)")

        specs = [
            ("valid", 8443, ["--cert", "/disk/tls/valid.cert",
                             "--key", "/disk/tls/valid.key"]),
            ("tls12", 8444, ["--tls12", "--cert", "/disk/tls/tls12.cert",
                             "--key", "/disk/tls/tls12.key"]),
            ("wrong", 8445, ["--cert", "/disk/tls/wrong.cert",
                             "--key", "/disk/tls/wrong.key"]),
            ("untrusted", 8446, ["--cert", "/disk/tls/untrusted.cert",
                                 "--key", "/disk/tls/untrusted.key"]),
            ("expired", 8447, ["--cert", "/disk/tls/expired.cert",
                               "--key", "/disk/tls/expired.key"]),
            ("garbage", 8448, ["--plain"]),
            ("redirect", 8449, ["--cert", "/disk/tls/valid.cert",
                                "--key", "/disk/tls/valid.key",
                                "--redirect", "https://127.0.0.1:8450/final"]),
            ("final", 8450, ["--cert", "/disk/tls/valid.cert",
                             "--key", "/disk/tls/valid.key"]),
            ("plain-redirect", 8451,
             ["--plain", "--redirect",
              "https://127.0.0.1:8452/final?from=http"]),
            ("upgrade-final", 8452, ["--cert", "/disk/tls/valid.cert",
                                     "--key", "/disk/tls/valid.key"]),
            ("downgrade-tls", 8453,
             ["--cert", "/disk/tls/valid.cert", "--key", "/disk/tls/valid.key",
              "--downgrade", "http://127.0.0.1:8454/leak"]),
            ("downgrade-plain", 8454, ["--plain"]),
            ("post", 8455, ["--cert", "/disk/tls/valid.cert",
                            "--key", "/disk/tls/valid.key"]),
        ]

        # --- image with the server and trust anchor ------------------------
        files = [
            (server, "/bin/tlsserver"),
            (ca_der, "/tls/ca.der"),
            (valid_d[0], "/tls/valid.cert"), (valid_d[1], "/tls/valid.key"),
            (tls12_d[0], "/tls/tls12.cert"), (tls12_d[1], "/tls/tls12.key"),
            (wrong_d[0], "/tls/wrong.cert"), (wrong_d[1], "/tls/wrong.key"),
            (untrusted_d[0], "/tls/untrusted.cert"),
            (untrusted_d[1], "/tls/untrusted.key"),
            (expired_d[0], "/tls/expired.cert"), (expired_d[1], "/tls/expired.key"),
        ]

        disk = it.inject_files(args.image, files, work)
        note(f"test image {disk}")

        a = bt.argparse.Namespace() if False else type("A", (), {})()
        a.qemu = args.qemu
        a.image = disk
        a.timeout = args.timeout
        a.net = True
        a.kvm = os.path.exists("/dev/kvm") and not args.no_kvm
        a.keep = args.keep
        a.http_port = 0
        # No QEMU guestfwd: all HTTPS traffic is guest loopback to the Linux
        # fixture, which accepts multiple connections.
        sess = bt.Session(a, guestfwd=[])
        note(f"booting {args.image} (BIOS, TCG, in-guest HTTPS fixture)")
        sess.start()

        def until(needle: bytes, timeout=120.0):
            return sess.serial.read_until(needle, timeout=timeout)

        boot = until(b"ferrum:/#", timeout=args.timeout)
        note("boot prompt seen")
        if b"KERNEL PANIC" in boot:
            raise bt.Fail("kernel panic during boot")

        # Start the static Linux HTTPS/HTTP fixtures.  Each prints READY after
        # bind; wait for that exact port so a failed spawn is not silent.  The
        # shell line editor can still be settling when the prompt first
        # appears under TCG, and the 16550 FIFO drops 0.012 s bursts on a
        # loaded host, so give the prompt a beat and type at the driver's
        # normal 0.04 s cadence.
        time.sleep(1.0)
        for name, port, extra in specs:
            cmd = f"linux-spawn /disk/bin/tlsserver --port {port} " + " ".join(extra)
            sess.serial.type_text(cmd.encode() + b"\n", delay=0.04)
            mark = f"TLS-SERVER-READY port={port}".encode()
            try:
                until(mark, timeout=args.timeout)
            except bt.Fail as exc:
                raise bt.Fail(f"tls fixture {name} did not start: {exc}")
        note(f"started {len(specs)} in-guest HTTPS/HTTP fixtures")

        sess.serial.type_text(
            b"run /bin/browser --ca /disk/tls/ca.der "
            b"https://127.0.0.1:8443/\n", delay=0.02)
        load = sess.read_line_after(b"[browser] ", timeout=args.timeout)
        note("browser log: " + load.decode("latin-1", "replace").strip())
        check(b"status=200" in load, "trusted HTTPS page returns 200")
        check(b"secure=1" in load, "browser marks the page secure")
        check(b"tlsver=13" in load, "TLS 1.3 negotiated")
        check(b"title=TLS-OK" in load, "HTTPS page title parsed")
        png, w, h, px = sess.screenshot("browser-tls-ok", settle=2.0)
        shots.append(png)
        st = bt.stats(px, w, h)
        note(f"  screenshot {png} colors={st['colors']} green={st['green']} bright={st['bright']}")
        check(st["green"] > 300, "green HTTPS fixture accent bar painted")
        # The sampled whole-frame bright count includes the two page text runs
        # (~175 samples), toolbar chrome and the live status clock.  The clock
        # digits make 250 flaky under TCG; 200 still requires the body text.
        check(st["bright"] > 200, "HTTPS page body text visible")

        def navigate(url, timeout=None):
            sess.serial.type_text(b"\x0c", delay=0.15)
            time.sleep(0.25)
            sess.serial.type_text(url.encode() + b"\n", delay=0.28)
            got = sess.read_line_after(b"[browser] ", timeout=timeout or args.timeout)
            note("browser log: " + got.decode("latin-1", "replace").strip())
            return got

        load = navigate("https://127.0.0.1:8444/")
        check(b"status=200" in load, "TLS 1.2 page returns 200")
        check(b"tlsver=12" in load, "TLS 1.2 negotiated")
        check(b"title=TLS-OK" in load, "TLS 1.2 title parsed")

        load = navigate("https://127.0.0.1:8443/chunked")
        check(b"status=200" in load, "chunked HTTPS response returns 200")
        check(b"title=TLS-CHUNKED" in load, "chunked body decoded and title parsed")

        load = navigate("https://127.0.0.1:8449/redirect")
        check(b"status=200" in load, "HTTPS redirect followed to 200")
        check(b"title=TLS-FINAL" in load, "HTTPS redirect landed on /final")
        check(b"final=https://127.0.0.1:8450/final" in load,
              "final URL is the HTTPS redirect target")

        load = navigate("http://127.0.0.1:8451/to-tls")
        check(b"status=200" in load, "http->https redirect returns 200")
        check(b"secure=1" in load, "redirect upgraded to a secure page")
        check(b"tlsver=13" in load, "upgraded redirect used TLS 1.3")
        check(b"title=TLS-FINAL" in load, "upgraded redirect rendered /final")

        load = navigate("https://127.0.0.1:8445/")
        low = load.lower()
        check(b"status=tls" in load, "wrong-hostname certificate rejected")
        check(b"title=TLS connection failed" in load,
              "wrong-hostname failure has a TLS error page")
        transcript = bytes(sess.serial.transcript)
        check((b"err=" in load or b"tlsmsg=" in load) and
              (b"NotValidForName" in transcript or b"not valid for name" in transcript.lower()),
              "wrong-hostname reason names the host-name check")
        png, w, h, px = sess.screenshot("browser-tls-bad-name", settle=1.5)
        shots.append(png)
        check(bt.stats(px, w, h)["bright"] > 100,
              "wrong-hostname error text visible")

        load = navigate("https://127.0.0.1:8446/")
        low = load.lower()
        check(b"status=tls" in load, "untrusted CA rejected")
        check(b"title=TLS connection failed" in load,
              "untrusted CA failure has a TLS error page")
        transcript = bytes(sess.serial.transcript)
        check((b"err=" in load or b"tlsmsg=" in load) and b"UnknownIssuer" in transcript,
              "untrusted CA reason is UnknownIssuer")

        load = navigate("https://127.0.0.1:8447/")
        low = load.lower()
        check(b"status=tls" in load, "expired certificate rejected")
        check(b"title=TLS connection failed" in load,
              "expired-certificate failure has a TLS error page")
        transcript = bytes(sess.serial.transcript)
        check((b"err=" in load or b"tlsmsg=" in load) and b"expired" in transcript.lower(),
              "expired-certificate reason names expiry")

        load = navigate("https://127.0.0.1:8448/")
        check(b"status=tls" in load, "plaintext server on https port fails cleanly")
        check(b"title=TLS connection failed" in load,
              "protocol failure has a TLS error page")
        check((b"err=" in load or b"tlsmsg=" in load) and b"TCP connect failed" not in load,
              "protocol failure carries a TLS/rustls reason")

        load = navigate("https://127.0.0.1:8453/downgrade")
        check(b"title=TLS downgrade blocked" in load,
              "https->http redirect is refused")
        check(b"status=error" in load, "downgrade is not reported as a secure load")
        time.sleep(0.5)
        check(b"PLAIN-HIT /leak" not in bytes(sess.serial.transcript),
              "plaintext downgrade target was never contacted")
        png, w, h, px = sess.screenshot("browser-tls-downgrade", settle=1.0)
        shots.append(png)

        load = navigate("https://127.0.0.1:8455/final")
        check(b"status=200" in load and b"secure=1" in load,
              "valid HTTPS still works after every failure")
        check(b"title=TLS-FINAL" in load, "post-failure page rendered")

        # The fixture ready lines prove the in-guest servers were live; the
        # browser checks above prove each handshake/result.
        session_log = bytes(sess.serial.transcript)
        for name, port, _extra in specs:
            check(f"TLS-SERVER-READY port={port}".encode() in session_log,
                  f"in-guest fixture {name} started")

        sess.serial.send(b"\x11")
        tail = sess.serial.read_until(b"ferrum:/#", timeout=30)
        note("serial after Ctrl+Q: " +
             tail.decode("latin-1", "replace").strip().splitlines()[-1])
        check(b"run: pid" in tail and b"exited (0)" in tail,
              "Ctrl+Q exited the TLS browser with status 0")
        png, w, h, px = sess.screenshot("browser-tls-shell", settle=0.8)
        shots.append(png)

    except bt.Fail as exc:
        note(f"FAILED: {exc}")
        failures.append(str(exc))
    except Exception as exc:  # noqa: BLE001
        import traceback
        traceback.print_exc()
        note(f"FAILED: {type(exc).__name__}: {exc}")
        failures.append(str(exc))
    finally:
        if sess is not None:
            try:
                if sess.serial:
                    sess.serial.drain(0.3)
            except Exception:
                pass
            sess.stop()
        try:
            logtext = "\n".join(log) + "\n"
            if sess is not None and sess.serial:
                logtext += "\n--- serial transcript ---\n"
                logtext += bytes(sess.serial.transcript).decode(
                    "latin-1", "replace")
            with open(os.path.join(BUILD, "browser-tls-test.log"), "w") as f:
                f.write(logtext)
            note(f"log: {os.path.join(BUILD, 'browser-tls-test.log')}")
        except Exception:
            pass
        if not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        else:
            note(f"kept temp dir: {work}")

    note("")
    note("screenshots:")
    for s in shots:
        note(f"  {s}")
    note("")
    if failures:
        note(f"RESULT: FAIL ({len(failures)} checks)")
        for f in failures:
            note(f"  - {f}")
        return 1
    note("RESULT: PASS")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--image", default=os.path.join(BUILD, "ferrum-bios.img"))
    ap.add_argument("--qemu", default="qemu-system-x86_64")
    ap.add_argument("--timeout", type=float, default=240.0)
    ap.add_argument("--no-kvm", action="store_true")
    ap.add_argument("--keep", action="store_true", help="keep certs and disk copy")
    return run(ap.parse_args())


if __name__ == "__main__":
    sys.exit(main())
