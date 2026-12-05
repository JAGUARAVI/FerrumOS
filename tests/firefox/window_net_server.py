#!/usr/bin/env python3
"""Loopback HTTP/HTTPS fixture server for the Firefox network window gate.

The guest reaches the host through QEMU user networking at 10.0.2.2.  Three
listeners are used:

* HTTP  -- serves the fixture and `/redirect` (302 to the HTTPS listener);
* HTTPS -- serves the fixture with a certificate signed by the gate's test CA
  (that CA is imported into the guest profile's NSS store);
* BAD   -- serves the same fixture with a self-signed certificate that is not
  in NSS; the guest must reject it and render its certificate-error page.

Every request, TLS handshake failure and serve decision is written as one JSON
object per line to the log.  The gate reads that log and asserts the redirect
chain, the trusted HTTPS GET and the failed untrusted handshake.  This is what
makes "no silent plaintext fallback" checkable from outside the guest.
"""
from __future__ import annotations

import argparse
import json
import os
import ssl
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

FIXTURE = "window-net.html"


class Log:
    def __init__(self, path: str):
        self.path = path
        self.lock = threading.Lock()
        self.f = open(path, "a", buffering=1, encoding="utf-8")

    def write(self, **fields) -> None:
        fields.setdefault("t", round(time.time(), 3))
        line = json.dumps(fields, sort_keys=True)
        with self.lock:
            self.f.write(line + "\n")
            self.f.flush()


class QuietServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, addr, handler, log: Log, scheme: str):
        self.log = log
        self.scheme = scheme
        super().__init__(addr, handler)

    def get_request(self):
        try:
            return super().get_request()
        except (ssl.SSLError, OSError) as e:
            # The client rejected our certificate (the BAD listener) or
            # aborted the handshake.  Record it; BaseServer continues serving.
            self.log.write(event="tls_error", scheme=self.scheme,
                           error=type(e).__name__, detail=str(e))
            raise


def make_handler(root: str, log: Log, scheme: str,
                 redirect_port: int | None):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        server_version = "FerrumWindowNet/1"

        def log_message(self, fmt, *args):
            return

        def _send(self, code: int, body: bytes = b"",
                  ctype: str = "text/plain; charset=utf-8",
                  extra: dict | None = None) -> None:
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            for k, v in (extra or {}).items():
                self.send_header(k, v)
            self.end_headers()
            if body:
                self.wfile.write(body)

        def _client_cert(self) -> dict:
            try:
                cert = self.connection.getpeercert()
            except (AttributeError, ValueError):
                return {}
            if not cert:
                return {}
            fields = {}
            for rdn in cert.get("subject", ()):
                for key, value in rdn:
                    fields[key] = value
            return {"client_cert_subject": dict(fields),
                    "client_cert_cn": fields.get("commonName", ""),
                    "client_cert_serial": cert.get("serialNumber", "")}

        def do_GET(self):
            path = self.path.split("?", 1)[0]
            if path == "/redirect" and scheme == "http" and redirect_port:
                target = f"https://10.0.2.2:{redirect_port}/{FIXTURE}"
                log.write(event="request", scheme=scheme, path=path,
                          status=302, location=target)
                self._send(302, b"", extra={"Location": target})
                return
            if path in ("/", "/" + FIXTURE):
                fp = os.path.join(root, FIXTURE)
                try:
                    body = open(fp, "rb").read()
                except OSError as e:
                    log.write(event="serve_error", scheme=scheme, path=path,
                              error=str(e))
                    self._send(500, b"fixture missing\n")
                    return
                log.write(event="request", scheme=scheme, path=path,
                          status=200, bytes=len(body), **self._client_cert())
                self._send(200, body, "text/html; charset=utf-8")
                return
            log.write(event="request", scheme=scheme, path=path, status=404)
            self._send(404, b"not found\n")

        def do_HEAD(self):
            self.do_GET()

    return Handler


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", required=True)
    ap.add_argument("--log", required=True)
    ap.add_argument("--cert", required=True)
    ap.add_argument("--key", required=True)
    ap.add_argument("--bad-cert", required=True)
    ap.add_argument("--bad-key", required=True)
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--require-client-cert", action="store_true")
    ap.add_argument("--client-ca", default=None)
    a = ap.parse_args()

    log = Log(a.log)

    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    ctx.load_cert_chain(a.cert, a.key)
    if a.require_client_cert:
        if not a.client_ca:
            raise SystemExit("--require-client-cert needs --client-ca")
        ctx.verify_mode = ssl.CERT_REQUIRED
        ctx.load_verify_locations(cafile=a.client_ca)
    https = QuietServer((a.host, 0),
                        make_handler(a.root, log, "https", None), log, "https")
    https.socket = ctx.wrap_socket(https.socket, server_side=True)
    https_port = https.server_address[1]

    bad_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    bad_ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    bad_ctx.load_cert_chain(a.bad_cert, a.bad_key)
    bad = QuietServer((a.host, 0),
                      make_handler(a.root, log, "bad-https", None), log,
                      "bad-https")
    bad.socket = bad_ctx.wrap_socket(bad.socket, server_side=True)
    bad_port = bad.server_address[1]

    http = QuietServer((a.host, 0),
                       make_handler(a.root, log, "http", https_port), log,
                       "http")

    for srv, name in ((http, "http"), (https, "https"), (bad, "bad")):
        threading.Thread(target=srv.serve_forever, daemon=True,
                         name=name).start()

    ready = {
        "event": "ready",
        "http": http.server_address[1],
        "https": https_port,
        "bad": bad_port,
        "cert": os.path.abspath(a.cert),
        "bad_cert": os.path.abspath(a.bad_cert),
        "require_client_cert": bool(a.require_client_cert),
    }
    log.write(**ready)
    print("WINDOW-NET-READY " + json.dumps(ready, sort_keys=True), flush=True)
    try:
        while True:
            time.sleep(3600)
    except KeyboardInterrupt:
        pass
    finally:
        for srv in (http, https, bad):
            srv.shutdown()
    return 0


if __name__ == "__main__":
    sys.exit(main())
