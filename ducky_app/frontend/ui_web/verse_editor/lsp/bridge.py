"""Start verse-lsp and read and write its framed messages (the window's editor has its own in Rust)."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

_CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)


def _spawn_lsp_hidden(lsp_path: Path, cwd: str) -> subprocess.Popen[bytes]:
    """Start verse-lsp without a visible console window on Windows."""
    kwargs: dict[str, object] = {
        "stdin": subprocess.PIPE,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "cwd": cwd,
        "bufsize": 0,
    }
    if sys.platform == "win32":
        kwargs["creationflags"] = _CREATE_NO_WINDOW
        startupinfo = subprocess.STARTUPINFO()
        startupinfo.dwFlags |= subprocess.STARTF_USESHOWWINDOW
        startupinfo.wShowWindow = subprocess.SW_HIDE
        kwargs["startupinfo"] = startupinfo
    return subprocess.Popen([str(lsp_path)], **kwargs)  # type: ignore[arg-type]


def _read_exact_stream(stream, n: int) -> bytes:
    """Read exactly n bytes from a pipe/file stream (bufsize=0 may return partial reads)."""
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def _lsp_read_message(stream) -> str | None:
    """Read LSP Content-Length framed message from stdout."""
    headers: dict[str, str] = {}
    while True:
        line = stream.readline()
        if not line:
            return None
        decoded = line.decode("utf-8", errors="replace").strip()
        if not decoded:
            break
        if ":" in decoded:
            k, v = decoded.split(":", 1)
            headers[k.strip().lower()] = v.strip()
    length = int(headers.get("content-length", "0"))
    if length <= 0:
        return None
    body = _read_exact_stream(stream, length)
    if len(body) < length:
        return None
    return body.decode("utf-8", errors="replace")


def _lsp_write_message(stream, text: str) -> None:
    data = text.encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    stream.write(header + data)
    stream.flush()
