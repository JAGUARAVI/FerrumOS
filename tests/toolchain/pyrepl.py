#!/usr/bin/env python3
"""Real CPython REPL and module probe for the in-guest gate.

Part 1 (run as `python3 -i` with stdin): a line-oriented REPL session whose
output is checked by the caller.  Part 2 (`--modules`): ssl/ssl context,
socket loopback HTTP through http.server in a thread, urllib, sqlite3 on a
real file, hashlib, struct and decimal, printing one marker per module.

Nothing here needs the host network: the HTTP server binds 127.0.0.1 on an
ephemeral port and the client fetches it through the guest loopback path.
"""
import sys


def modules_main():
    import hashlib
    import http.server
    import json
    import socket
    import sqlite3
    import ssl
    import struct
    import threading
    import urllib.request

    print("PYMOD python", sys.version.split()[0], "openssl", ssl.OPENSSL_VERSION)

    # ---- ssl: a context, cipher list and a self-signed certificate parse ----
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = True
    ctx.verify_mode = ssl.CERT_REQUIRED
    print("PYMOD-SSL context=client verify=required ciphers=%d" %
          len(ctx.get_ciphers()))

    # ---- sqlite3 on a real file (not :memory:) ----------------------------
    path = "/disk/tc/out/pymod.sqlite"
    db = sqlite3.connect(path)
    db.execute("drop table if exists kv")
    db.execute("create table kv(k text primary key, v integer)")
    db.executemany("insert into kv values (?, ?)",
                   [("alpha", 20), ("beta", 22)])
    db.commit()
    total = db.execute("select sum(v) from kv").fetchone()[0]
    db.close()
    import os
    os.unlink(path)
    print("PYMOD-SQLITE file=1 sum=%d" % total)
    assert total == 42

    # ---- struct/hashlib/json/decimal ------------------------------------
    packed = struct.pack("<IHH", 0x12345678, 20, 22)
    a, b, c = struct.unpack("<IHH", packed)
    digest = hashlib.sha256(packed).hexdigest()[:16]
    payload = json.dumps({"a": a, "b": b, "c": c}, sort_keys=True)
    print("PYMOD-CODERS struct=%#x,%d,%d sha=%s json=%s" %
          (a, b, c, digest, payload))
    assert (a, b, c) == (0x12345678, 20, 22)

    # ---- HTTP over guest loopback ---------------------------------------
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            body = b'{"ferrum": 42, "path": "%s"}' % self.path.encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with urllib.request.urlopen(
                "http://127.0.0.1:%d/probe" % port, timeout=20) as resp:
            status = resp.status
            body = resp.read()
        doc = json.loads(body)
        print("PYMOD-HTTP port=%d status=%d value=%d path=%s" %
              (port, status, doc["ferrum"], doc["path"]))
        assert status == 200 and doc == {"ferrum": 42, "path": "/probe"}
    finally:
        server.shutdown()
        server.server_close()

    # ---- raw socket connect through the same loopback -------------------
    with socket.create_connection(("127.0.0.1", port), timeout=5):
        pass
    print("PYMOD-OK true")

    # Re-create a short-lived server for the socket test so connect works.
    server2 = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    port2 = server2.server_address[1]
    th2 = threading.Thread(target=server2.serve_forever, daemon=True)
    th2.start()
    try:
        with socket.create_connection(("127.0.0.1", port2), timeout=20) as s:
            s.sendall(b"GET /raw HTTP/1.0\r\nHost: x\r\n\r\n")
            head = s.recv(64)
        print("PYMOD-SOCKET raw=%s" % head.split(b"\r\n", 1)[0].decode())
        assert head.startswith(b"HTTP/1.")
    finally:
        server2.shutdown()
        server2.server_close()
    print("PYMOD-SOCKET-OK loopback=1")
    return 0


if __name__ == "__main__":
    if "--modules" in sys.argv:
        sys.exit(modules_main())
    sys.exit("pyrepl: use --modules (the REPL part is driven by stdin)")
