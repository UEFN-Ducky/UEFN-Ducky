"""Minimal WebSocket framing helpers (loopback bridge)."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import socket
import struct
import urllib.parse
from typing import Any

_WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
_LOOPBACK = frozenset({"127.0.0.1", "localhost", "::1"})
# The answer to a refused upgrade: no replay, no input, the slot untouched.
REFUSED = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"


def upgrade_allowed(req: bytes, token: str) -> bool:
    """The upgrade carries this socket's token (``?t=``, from the ``ws_url`` Ducky handed out)
    and no foreign page's Origin. Browsers don't apply CORS to WebSockets, so without these
    any page could scan loopback ports, read a terminal's scrollback and type into it."""
    lines = req.decode("utf-8", errors="replace").split("\r\n")
    parts = lines[0].split(" ") if lines else []
    target = parts[1] if len(parts) > 1 else ""
    given = urllib.parse.parse_qs(urllib.parse.urlsplit(target).query).get("t", [""])[0]
    origin = ""
    for line in lines[1:]:
        if line.lower().startswith("origin:"):
            origin = line.split(":", 1)[1].strip()
    if origin and urllib.parse.urlsplit(origin).hostname not in _LOOPBACK:
        return False
    return bool(token) and hmac.compare_digest(given.encode("utf-8"), token.encode("utf-8"))


def ws_accept_key(key: str) -> str:
    digest = hashlib.sha1((key + _WS_GUID).encode()).digest()
    return base64.b64encode(digest).decode()


def read_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise ConnectionError("socket closed")
        buf.extend(chunk)
    return bytes(buf)


def parse_ws_frame_ex(sock: socket.socket) -> tuple[int, bytes]:
    header = read_exact(sock, 2)
    opcode = header[0] & 0x0F
    masked = (header[1] & 0x80) != 0
    length = header[1] & 0x7F
    if length == 126:
        length = struct.unpack("!H", read_exact(sock, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", read_exact(sock, 8))[0]
    mask = read_exact(sock, 4) if masked else b""
    payload = read_exact(sock, length)
    if masked:
        payload = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
    return opcode, payload


def parse_ws_frame(sock: socket.socket) -> bytes:
    _opcode, payload = parse_ws_frame_ex(sock)
    return payload


def send_ws_text(sock: socket.socket, text: str) -> None:
    _send_ws(sock, 0x81, text.encode("utf-8"))


def send_ws_binary(sock: socket.socket, data: bytes) -> None:
    _send_ws(sock, 0x82, data)


def send_ws_pong(sock: socket.socket, data: bytes) -> None:
    _send_ws(sock, 0x8A, data)


def _send_ws(sock: socket.socket, opcode: int, data: bytes) -> None:
    frame = bytearray([opcode])
    ln = len(data)
    if ln < 126:
        frame.append(ln)
    elif ln < 65536:
        frame.append(126)
        frame.extend(struct.pack("!H", ln))
    else:
        frame.append(127)
        frame.extend(struct.pack("!Q", ln))
    frame.extend(data)
    sock.sendall(frame)


def send_ws_json(sock: socket.socket, payload: dict[str, Any]) -> None:
    send_ws_text(sock, json.dumps(payload, ensure_ascii=False))


def handshake_websocket(client: socket.socket, req: bytes) -> None:
    headers: dict[str, str] = {}
    for line in req.decode("utf-8", errors="replace").split("\r\n")[1:]:
        if ":" in line:
            k, v = line.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    client.sendall(websocket_upgrade_response(headers.get("sec-websocket-key", "")))


def websocket_upgrade_response(key: str) -> bytes:
    accept = ws_accept_key(key)
    return (
        "HTTP/1.1 101 Switching Protocols\r\n"
        "Upgrade: websocket\r\n"
        "Connection: Upgrade\r\n"
        f"Sec-WebSocket-Accept: {accept}\r\n\r\n"
    ).encode()
