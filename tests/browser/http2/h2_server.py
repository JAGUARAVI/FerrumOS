#!/usr/bin/env python3
"""Minimal HTTP/2 + HPACK test origin for tests/browser/http2/http2_test.py.

This is a *fixture*, not a general server.  It speaks just enough HTTP/2 to
exercise the FerrumOS browser client: preface, SETTINGS/ACK, HEADERS and
CONTINUATION (including Huffman literals), DATA with END_STREAM, PING,
WINDOW_UPDATE, RST_STREAM, GOAWAY and deliberately malformed frames/HPACK.

It is intentionally independent of Python's ``h2``/``hpack`` packages so the
test runs on a bare host.  The Huffman table is generated from the same RFC
7541 Appendix B data as the guest decoder.

TLS is provided by Python's ssl module with an ALPN list chosen per server:
  * ["h2"]           normal HTTP/2 origin
  * ["http/1.1"]     fallback origin
  * []               no ALPN selection; legacy HTTP/1.1 fallback
A separate tiny HTTP/1.1 responder is used for the fallback cases.
"""

from __future__ import annotations

import socket
import ssl
import threading

from gen_hpack_tables import CODES

PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"

DATA = 0x0
HEADERS = 0x1
PRIORITY = 0x2
RST_STREAM = 0x3
SETTINGS = 0x4
PUSH_PROMISE = 0x5
PING = 0x6
GOAWAY = 0x7
WINDOW_UPDATE = 0x8
CONTINUATION = 0x9

END_STREAM = 0x1
ACK = 0x1
END_HEADERS = 0x4
PADDED = 0x8
PRIORITY_FLAG = 0x20

STATIC = [
    (b":authority", b""),
    (b":method", b"GET"),
    (b":method", b"POST"),
    (b":path", b"/"),
    (b":path", b"/index.html"),
    (b":scheme", b"http"),
    (b":scheme", b"https"),
    (b":status", b"200"),
    (b":status", b"204"),
    (b":status", b"206"),
    (b":status", b"304"),
    (b":status", b"400"),
    (b":status", b"404"),
    (b":status", b"500"),
    (b"accept-charset", b""),
    (b"accept-encoding", b"gzip, deflate"),
    (b"accept-language", b""),
    (b"accept-ranges", b""),
    (b"accept", b""),
    (b"access-control-allow-origin", b""),
    (b"age", b""),
    (b"allow", b""),
    (b"authorization", b""),
    (b"cache-control", b""),
    (b"content-disposition", b""),
    (b"content-encoding", b""),
    (b"content-language", b""),
    (b"content-length", b""),
    (b"content-location", b""),
    (b"content-range", b""),
    (b"content-type", b""),
    (b"cookie", b""),
    (b"date", b""),
    (b"etag", b""),
    (b"expect", b""),
    (b"expires", b""),
    (b"from", b""),
    (b"host", b""),
    (b"if-match", b""),
    (b"if-modified-since", b""),
    (b"if-none-match", b""),
    (b"if-range", b""),
    (b"if-unmodified-since", b""),
    (b"last-modified", b""),
    (b"link", b""),
    (b"location", b""),
    (b"max-forwards", b""),
    (b"proxy-authenticate", b""),
    (b"proxy-authorization", b""),
    (b"range", b""),
    (b"referer", b""),
    (b"refresh", b""),
    (b"retry-after", b""),
    (b"server", b""),
    (b"set-cookie", b""),
    (b"strict-transport-security", b""),
    (b"transfer-encoding", b""),
    (b"user-agent", b""),
    (b"vary", b""),
    (b"via", b""),
    (b"www-authenticate", b""),
]


def build_tree():
    nodes = [[None, None]]
    for sym, (code, ln) in enumerate(CODES):
        n = 0
        for b in range(ln - 1, -1, -1):
            bit = (code >> b) & 1
            if b == 0:
                assert nodes[n][bit] is None
                nodes[n][bit] = -(sym + 1)
            else:
                nxt = nodes[n][bit]
                if nxt is None:
                    nodes[n][bit] = len(nodes)
                    nodes.append([None, None])
                    n = nodes[n][bit]
                else:
                    n = nxt
    return nodes


HUFF_TREE = build_tree()


def huff_encode(data: bytes) -> bytes:
    acc = 0
    bits = 0
    out = bytearray()
    for b in data:
        code, ln = CODES[b]
        acc = (acc << ln) | code
        bits += ln
        while bits >= 8:
            bits -= 8
            out.append((acc >> bits) & 0xFF)
    if bits:
        pad = 8 - bits
        out.append(((acc << pad) | ((1 << pad) - 1)) & 0xFF)
    return bytes(out)


def huff_decode(data: bytes) -> bytes:
    out = bytearray()
    node = 0
    pending = 0
    pending_ones = True
    for byte in data:
        for k in range(7, -1, -1):
            bit = (byte >> k) & 1
            pending += 1
            if bit == 0:
                pending_ones = False
            child = HUFF_TREE[node][bit]
            if child < 0:
                sym = -child - 1
                if sym == 256:
                    raise ValueError("HPACK Huffman EOS")
                out.append(sym)
                node = 0
                pending = 0
                pending_ones = True
            else:
                node = child
    if pending > 7 or (pending and not pending_ones):
        raise ValueError("bad HPACK Huffman padding")
    return bytes(out)


def enc_int(value: int, prefix: int, first: int = 0) -> bytes:
    mask = (1 << prefix) - 1
    if value < mask:
        return bytes([first | value])
    out = bytearray([first | mask])
    value -= mask
    while value >= 128:
        out.append((value & 0x7F) | 0x80)
        value >>= 7
    out.append(value)
    return bytes(out)


def enc_str(data: bytes, huffman: bool = False) -> bytes:
    raw = huff_encode(data) if huffman else data
    return enc_int(len(raw), 7, 0x80 if huffman else 0) + raw


def find_name(name: bytes):
    for i, (n, _v) in enumerate(STATIC, 1):
        if n == name:
            return i
    return 0


def find_exact(name: bytes, value: bytes):
    for i, (n, v) in enumerate(STATIC, 1):
        if n == name and v == value:
            return i
    return 0


def encode_headers(headers, huffman: bool = False) -> bytes:
    out = bytearray()
    for name, value in headers:
        idx = find_exact(name, value)
        if idx:
            out += enc_int(idx, 7, 0x80)
            continue
        name_idx = find_name(name)
        if name_idx:
            out += enc_int(name_idx, 4, 0)
        else:
            out += b"\x00" + enc_str(name, huffman)
        out += enc_str(value, huffman)
    return bytes(out)


class HpackDecoder:
    def __init__(self):
        self.dynamic = []
        self.max_size = 4096

    def entry(self, idx):
        if 1 <= idx <= len(STATIC):
            return STATIC[idx - 1]
        d = idx - len(STATIC) - 1
        if 0 <= d < len(self.dynamic):
            return self.dynamic[d]
        raise ValueError(f"HPACK index {idx} out of range")

    def get_int(self, block, pos, prefix):
        mask = (1 << prefix) - 1
        value = block[pos] & mask
        pos += 1
        if value < mask:
            return value, pos
        shift = 0
        count = 0
        while True:
            b = block[pos]
            pos += 1
            value += (b & 0x7F) << shift
            count += 1
            if not b & 0x80:
                return value, pos
            if count > 4 or value > 0xFFFFFF:
                raise ValueError("HPACK integer overflow")
            shift += 7

    def get_str(self, block, pos):
        huff = bool(block[pos] & 0x80)
        ln, pos = self.get_int(block, pos, 7)
        if ln > len(block) - pos:
            raise ValueError("HPACK string overrun")
        raw = block[pos:pos + ln]
        pos += ln
        return (huff_decode(raw) if huff else bytes(raw)), pos

    def decode(self, block: bytes):
        pos = 0
        headers = []
        size = 0
        fields = 0
        at_start = True
        while pos < len(block):
            b = block[pos]
            if b & 0x80:
                idx, pos = self.get_int(block, pos, 7)
                if idx == 0:
                    raise ValueError("HPACK index 0")
                name, value = self.entry(idx)
            elif b & 0x40:
                idx, pos = self.get_int(block, pos, 6)
                if idx:
                    name = self.entry(idx)[0]
                else:
                    name, pos = self.get_str(block, pos)
                value, pos = self.get_str(block, pos)
                self.dynamic.insert(0, (name, value))
                entry_size = len(name) + len(value) + 32
                while sum(len(n) + len(v) + 32 for n, v in self.dynamic) > self.max_size:
                    self.dynamic.pop()
            elif b & 0x20:
                if not at_start:
                    raise ValueError("HPACK size update after field")
                n, pos = self.get_int(block, pos, 5)
                if n > 4096:
                    raise ValueError("HPACK size update too large")
                self.max_size = n
                while sum(len(nm) + len(v) + 32 for nm, v in self.dynamic) > self.max_size:
                    self.dynamic.pop()
                continue
            else:
                idx, pos = self.get_int(block, pos, 4)
                if idx:
                    name = self.entry(idx)[0]
                else:
                    name, pos = self.get_str(block, pos)
                value, pos = self.get_str(block, pos)
            at_start = False
            fields += 1
            size += len(name) + len(value) + 32
            if size > 64 * 1024 or fields > 256:
                raise ValueError("HPACK header list too large")
            headers.append((name, value))
        return headers


def frame(typ: int, flags: int, sid: int, payload: bytes) -> bytes:
    n = len(payload)
    return (
        n.to_bytes(3, "big")
        + bytes([typ, flags])
        + (sid & 0x7FFFFFFF).to_bytes(4, "big")
        + payload
    )


def read_exact(sock, n: int) -> bytes:
    out = bytearray()
    while len(out) < n:
        chunk = sock.recv(n - len(out))
        if not chunk:
            raise ConnectionError("peer closed")
        out += chunk
    return bytes(out)


def read_frame(sock):
    hdr = read_exact(sock, 9)
    ln = int.from_bytes(hdr[0:3], "big")
    typ = hdr[3]
    flags = hdr[4]
    sid = int.from_bytes(hdr[5:9], "big") & 0x7FFFFFFF
    payload = read_exact(sock, ln) if ln else b""
    return typ, flags, sid, payload


class H2Server:
    """TLS listener plus one thread per connection (fixture only)."""

    def __init__(self, cert, key, alpn, log, name, mode="h2", plain=False):
        self.log = log
        self.name = name
        self.mode = mode
        self.plain = plain
        self.ssl = None
        if not plain:
            self.ssl = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            self.ssl.load_cert_chain(cert, key)
            if alpn:
                self.ssl.set_alpn_protocols(list(alpn))
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(8)
        self.port = self.sock.getsockname()[1]
        self.thread = threading.Thread(target=self.accept_loop, daemon=True)
        self.thread.start()

    def note(self, *parts):
        self.log.append((" ".join(str(p) for p in parts)))

    def accept_loop(self):
        while True:
            try:
                raw, _addr = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self.handle, args=(raw,), daemon=True).start()

    def handle(self, raw):
        try:
            raw.settimeout(15)
            if self.plain:
                ssock = raw
            else:
                ssock = self.ssl.wrap_socket(raw, server_side=True)
        except Exception as exc:  # noqa: BLE001
            self.note(self.name, "handshake-error", type(exc).__name__)
            try:
                raw.close()
            except OSError:
                pass
            return
        try:
            ssock.settimeout(20)
            selected = "h2" if self.plain else ssock.selected_alpn_protocol()
            self.note(self.name, "tls", f"alpn={selected or 'none'}")
            if self.mode == "h2-http1":
                ssock.sendall(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n"
                    b"Content-Length: 9\r\nConnection: close\r\n\r\nH1-ON-H2!"
                )
                return
            if self.mode == "h1":
                self.serve_h1(ssock)
                return
            if self.mode == "noalpn":
                self.serve_h1(ssock)
                return
            if selected != "h2":
                self.note(self.name, "error", f"expected h2, got {selected}")
                return
            self.serve_h2(ssock)
            # Let the client send GOAWAY/close_notify before the fixture
            # closes.  Closing with unread bytes turns into a TCP RST and can
            # discard the final DATA frame on a loopback test.
            try:
                ssock.settimeout(1.0)
                while True:
                    typ, _flags, _sid, _payload = read_frame(ssock)
                    if typ == GOAWAY:
                        break
            except Exception:  # noqa: BLE001
                pass
        except Exception as exc:  # noqa: BLE001
            self.note(self.name, "conn-error", type(exc).__name__, str(exc)[:80])
        finally:
            try:
                ssock.close()
            except OSError:
                pass

    # -- HTTP/1.1 fallback -------------------------------------------------
    def serve_h1(self, ssock):
        buf = bytearray()
        while b"\r\n\r\n" not in buf and len(buf) < 8192:
            chunk = ssock.recv(2048)
            if not chunk:
                return
            buf += chunk
        line = bytes(buf).split(b"\r\n", 1)[0].decode("latin-1", "replace")
        path = line.split(" ")[1] if len(line.split(" ")) > 1 else "/"
        self.note(self.name, "h1-request", path)
        title = "H1-FALLBACK" if self.mode == "h1" else "H1-NOALPN"
        body = (
            f"<html><head><title>{title}</title></head><body>"
            f"<div style=\"background:#2fbf71;height:12px;width:420px\"></div>"
            f"<h1>{title}</h1><p>HTTP/1.1 path</p></body></html>"
        ).encode()
        head = (
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n"
            b"Content-Length: " + str(len(body)).encode() + b"\r\n"
            b"Connection: close\r\n\r\n"
        )
        ssock.sendall(head + body)

    # -- HTTP/2 ------------------------------------------------------------
    def serve_h2(self, ssock):
        if read_exact(ssock, len(PREFACE)) != PREFACE:
            self.note(self.name, "error", "bad preface")
            return
        ssock.sendall(frame(SETTINGS, 0, 0, b""))
        conn_window = 65535
        stream_window = 65535
        block = bytearray()
        path = None
        req_headers = []
        got_headers = False
        while not got_headers:
            typ, flags, sid, payload = read_frame(ssock)
            if typ == SETTINGS:
                if not flags & ACK:
                    i = 0
                    while i + 6 <= len(payload):
                        key = int.from_bytes(payload[i:i + 2], "big")
                        val = int.from_bytes(payload[i + 2:i + 6], "big")
                        if key == 0x4:  # INITIAL_WINDOW_SIZE
                            stream_window = val
                        i += 6
                    ssock.sendall(frame(SETTINGS, ACK, 0, b""))
            elif typ == WINDOW_UPDATE:
                if len(payload) == 4:
                    conn_window += int.from_bytes(payload, "big")
            elif typ == HEADERS:
                if sid != 1:
                    self.note(self.name, "error", f"headers sid={sid}")
                    return
                frag = payload
                if flags & PADDED:
                    pad = frag[0]
                    frag = frag[1:len(frag) - pad]
                if flags & PRIORITY_FLAG:
                    frag = frag[5:]
                block += frag
                while not flags & END_HEADERS:
                    typ2, flags2, sid2, payload2 = read_frame(ssock)
                    if typ2 != CONTINUATION or sid2 != 1:
                        self.note(self.name, "error", "bad continuation")
                        return
                    block += payload2
                    flags = flags2
                dec = HpackDecoder()
                req_headers = dec.decode(bytes(block))
                for n, v in req_headers:
                    if n == b":path":
                        path = v.decode("latin-1", "replace")
                got_headers = True
            elif typ in (PING,) and not flags & ACK:
                ssock.sendall(frame(PING, ACK, 0, payload))
            elif typ == GOAWAY:
                return
        if path is None:
            self.note(self.name, "error", "no :path")
            return
        self.note(self.name, "h2-request", path,
                  "hdr=" + ",".join(n.decode("latin-1", "replace") for n, _ in req_headers))
        self.respond(ssock, path, conn_window, stream_window)

    def send_header_block(self, ssock, block: bytes, end_stream: bool, flags_extra: int = 0):
        off = 0
        first = True
        while off < len(block) or first:
            chunk = block[off:off + 16384]
            last = off + len(chunk) >= len(block)
            flags = (END_HEADERS if last else 0)
            if first:
                flags |= flags_extra
                if end_stream:
                    flags |= END_STREAM
            ssock.sendall(frame(HEADERS if first else CONTINUATION, flags, 1, chunk))
            first = False
            off += len(chunk)
            if last:
                break

    def send_body(self, ssock, body: bytes, conn_window, stream_window):
        off = 0
        while off < len(body):
            n = min(16384, len(body) - off, conn_window, stream_window)
            if n <= 0:
                typ, flags, sid, payload = read_frame(ssock)
                if typ == WINDOW_UPDATE and len(payload) == 4:
                    inc = int.from_bytes(payload, "big")
                    if sid == 0:
                        conn_window += inc
                    elif sid == 1:
                        stream_window += inc
                continue
            chunk = body[off:off + n]
            off += n
            conn_window -= n
            stream_window -= n
            ssock.sendall(frame(DATA, END_STREAM if off == len(body) else 0, 1, chunk))

    def respond(self, ssock, path, conn_window, stream_window):
        base = path.split("?", 1)[0]
        if base == "/bad-frame":
            # HEADERS on stream 0 is a connection-level PROTOCOL_ERROR.
            ssock.sendall(frame(HEADERS, END_HEADERS | END_STREAM, 0, b"\x88"))
            return
        if base == "/bad-hpack":
            ssock.sendall(frame(HEADERS, END_HEADERS | END_STREAM, 1, b"\x80"))
            return
        if base == "/bad-continuation":
            block = encode_headers([(b":status", b"200")])
            ssock.sendall(frame(HEADERS, END_STREAM, 1, block))
            ssock.sendall(frame(PING, 0, 0, b"interleave"))
            return
        if base == "/oversize-headers":
            headers = [(b":status", b"200"), (b"x-oversize", b"A" * 70000)]
            block = encode_headers(headers)
            self.send_header_block(ssock, block, end_stream=True)
            return
        if base == "/rst":
            block = encode_headers([(b":status", b"200"), (b"content-type", b"text/html")])
            ssock.sendall(frame(HEADERS, END_HEADERS, 1, block))
            ssock.sendall(frame(RST_STREAM, 0, 1, (2).to_bytes(4, "big")))
            return
        if base == "/goaway":
            ssock.sendall(frame(GOAWAY, 0, 0, (1).to_bytes(4, "big") + (0).to_bytes(4, "big")))
            return
        if base == "/redirect":
            block = encode_headers([
                (b":status", b"302"),
                (b"location", b"/final"),
                (b"content-length", b"0"),
            ])
            self.send_header_block(ssock, block, end_stream=True)
            return
        if base == "/huff-redirect":
            block = encode_headers([
                (b":status", b"302"),
                (b"location", b"/huffman-final"),
                (b"content-length", b"0"),
            ], huffman=True)
            self.send_header_block(ssock, block, end_stream=True)
            return
        if base == "/large-header":
            block = encode_headers([
                (b":status", b"200"),
                (b"content-type", b"text/html"),
                (b"x-large", b"B" * 20000),
            ])
            body = (
                b"<html><head><title>H2-LARGE-HEADER</title></head><body>"
                b"<div style=\"background:#2fbf71;height:12px;width:460px\"></div>"
                b"<h1>large header block</h1></body></html>"
            )
            self.send_header_block(ssock, block, end_stream=False)
            self.send_body(ssock, body, conn_window, stream_window)
            return
        if base == "/large-body":
            body = (
                b"<html><head><title>H2-LARGE-BODY</title></head><body>"
                b"<div style=\"background:#2fbf71;height:12px;width:520px\"></div>"
                b"<h1>large body</h1><!--" + b"Z" * 300000 + b"--></body></html>"
            )
            block = encode_headers([
                (b":status", b"200"),
                (b"content-type", b"text/html"),
                (b"content-length", str(len(body)).encode()),
            ])
            self.send_header_block(ssock, block, end_stream=False)
            self.send_body(ssock, body, conn_window, stream_window)
            return
        if base == "/empty":
            block = encode_headers([(b":status", b"204"), (b"content-length", b"0")])
            self.send_header_block(ssock, block, end_stream=True)
            return

        titles = {
            "/": "H2-OK",
            "/final": "H2-FINAL",
            "/huffman-final": "H2-HUFF",
        }
        title = titles.get(base, "H2-PAGE")
        body = (
            f"<html><head><title>{title}</title></head><body>"
            f"<div style=\"background:#2fbf71;height:14px;width:520px\"></div>"
            f"<h1>HTTP/2 over rustls</h1><p>{title}</p></body></html>"
        ).encode()
        extra = []
        if base == "/huffman-final":
            extra.append((b"x-huffman", b"huffman header value works"))
        block = encode_headers(
            [(b":status", b"200"), (b"content-type", b"text/html"),
             (b"content-length", str(len(body)).encode())] + extra,
            huffman=(base == "/huffman-final"),
        )
        self.send_header_block(ssock, block, end_stream=False)
        self.send_body(ssock, body, conn_window, stream_window)
