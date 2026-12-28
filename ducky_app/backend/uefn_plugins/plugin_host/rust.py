"""The plugin host's line to Ducky-Backend: its panel methods over loopback HTTP.

Ducky-Backend starts the host with ``DUCKY_BACKEND_ORIGIN`` (``plugins/sidecar.rs``), so
app services (keys, settings, store data) come from Rust instead of old Python imports.
"""

from __future__ import annotations

import json
import os
import urllib.error
import urllib.request
from typing import Any

from .events import UNREADABLE, UNREADABLE_ANSWER, local_secret_headers

ORIGIN_ENV = "DUCKY_BACKEND_ORIGIN"
_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def origin() -> str:
    return os.environ.get(ORIGIN_ENV, "").strip().rstrip("/")


def call(name: str, args: Any = None, *, at: str | None = None, timeout: float | None = 120.0) -> Any:
    """One panel method answered by Ducky-Backend: its ``result``; raises when it refused or
    no backend is named."""
    base = (at if at is not None else origin()).rstrip("/")
    if not base:
        raise RuntimeError(f"{name}: no Ducky-Backend ({ORIGIN_ENV} is not set)")
    body = json.dumps({"args": args if args is not None else []}).encode("utf-8")
    req = urllib.request.Request(
        f"{base}/__panel_api/{name}", data=body, method="POST", headers={"Content-Type": "application/json", **local_secret_headers()}
    )
    try:
        with _OPENER.open(req, timeout=timeout) as resp:
            reply = json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as exc:
        with exc:  # it holds the connection open until closed
            try:
                reply = json.loads(exc.read() or b"{}")
            except (ValueError, *UNREADABLE_ANSWER):
                reply = {"ok": False, "error": f"HTTP {exc.code}"}
    except UNREADABLE_ANSWER as exc:
        raise RuntimeError(f"{name}: Ducky ran this, but {UNREADABLE}") from exc
    if not reply.get("ok"):
        raise RuntimeError(str(reply.get("error") or f"{name} failed"))
    return reply.get("result")
