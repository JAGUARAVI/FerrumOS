#!/usr/bin/env python3
"""OpenMail webhook receiver for the FerrumOS dev agent.

Security properties:
- binds to loopback only; the public path is a Cloudflare quick tunnel
- verifies X-Signature = HMAC-SHA256(secret, f"{X-Timestamp}.{raw_body}")
- rejects timestamps older/newer than 300 seconds
- deduplicates X-Event-Id, because delivery is at-least-once
- appends the raw event JSON to events.jsonl and returns 200 quickly
- never logs the webhook secret or signature
"""
from __future__ import annotations

import hashlib
import hmac
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

BASE = Path(__file__).resolve().parent
EVENTS = BASE / "events.jsonl"
SEEN = BASE / "seen-events.txt"
SECRET = os.environ.get("OPENMAIL_WEBHOOK_SECRET", "")
PORT = int(os.environ.get("OPENMAIL_HOOK_PORT", "8787"))
PATH = os.environ.get("OPENMAIL_HOOK_PATH", "/hooks/openmail")
MAX_BODY = 1 << 20
MAX_SKEW = 300

if not SECRET:
    print("OPENMAIL_WEBHOOK_SECRET is not set", file=sys.stderr)
    sys.exit(2)

seen: set[str] = set()
if SEEN.exists():
    seen = {line.strip() for line in SEEN.read_text().splitlines() if line.strip()}

started = time.time()
received = 0
rejected = 0


def append_seen(event_id: str) -> None:
    seen.add(event_id)
    with SEEN.open("a", encoding="utf-8") as f:
        f.write(event_id + "\n")


class Handler(BaseHTTPRequestHandler):
    server_version = "FerrumOpenMailHook/1.0"

    def log_message(self, fmt: str, *args) -> None:
        # Keep the access log, but never include the signature header.
        print(f"{self.address_string()} {fmt % args}", file=sys.stderr, flush=True)

    def _json(self, code: int, obj: dict) -> None:
        body = json.dumps(obj, separators=(",", ":")).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:
        if self.path.split("?", 1)[0] == "/health":
            self._json(200, {
                "ok": True,
                "uptime_s": round(time.time() - started, 1),
                "events": received,
                "rejected": rejected,
                "seen": len(seen),
            })
            return
        self._json(404, {"error": "not found"})

    def do_POST(self) -> None:
        global received, rejected
        if self.path.split("?", 1)[0] != PATH:
            self._json(404, {"error": "not found"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            self._json(400, {"error": "bad content length"})
            return
        if length <= 0 or length > MAX_BODY:
            self._json(413, {"error": "bad body size"})
            return
        raw = self.rfile.read(length)
        ts = self.headers.get("X-Timestamp", "")
        sig = self.headers.get("X-Signature", "")
        event_id = self.headers.get("X-Event-Id", "")
        try:
            age = abs(time.time() - int(ts))
        except ValueError:
            self._json(401, {"error": "invalid timestamp"})
            rejected += 1
            return
        if age > MAX_SKEW:
            self._json(401, {"error": "stale timestamp"})
            rejected += 1
            return
        expected = hmac.new(
            SECRET.encode(), ts.encode() + b"." + raw, hashlib.sha256
        ).hexdigest()
        if not hmac.compare_digest(sig, expected):
            self._json(401, {"error": "invalid signature"})
            rejected += 1
            return
        try:
            event = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._json(400, {"error": "invalid json"})
            rejected += 1
            return
        event_id = event_id or str(event.get("event_id", ""))
        if event_id and event_id in seen:
            self._json(200, {"ok": True, "duplicate": True})
            return
        record = {
            "received_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "event_id": event_id,
            "event": event,
        }
        with EVENTS.open("a", encoding="utf-8") as f:
            f.write(json.dumps(record, separators=(",", ":")) + "\n")
        if event_id:
            append_seen(event_id)
        received += 1
        self._json(200, {"ok": True})


def main() -> None:
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    print(f"listening on 127.0.0.1:{PORT}{PATH}; events={EVENTS}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
