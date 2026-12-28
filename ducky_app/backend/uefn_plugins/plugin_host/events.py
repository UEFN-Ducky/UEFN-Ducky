"""UI events from plugin code to Ducky's windows.

In the plugin host, ``sidecar.main`` points ``push_ui_event`` at the Rust backend's
event stream. Any other process (an agent's tool server, a test) forwards each event to
Ducky-Backend's loopback ``/__panel_event``; a single daemon sender batches bursts.
Callers import ``push_ui_event`` when they send, so the host's swap reaches them.
"""

from __future__ import annotations

import http.client
import json
import queue
import threading
import urllib.request
from typing import Any

_queue: queue.Queue[dict[str, Any]] = queue.Queue(maxsize=4000)
_started = False
_lock = threading.Lock()

# The launcher's local secret (``server::SECRET_HEADER``): Ducky's own local callers send it.
SECRET_HEADER = "X-Ducky-Local-Secret"

# An answer of a local program that came but can't be read. An antivirus that scans local
# traffic (AVG) turns `Content-Length` into `Transfer-Encoding: chunked` and leaves the body.
# Neither is an OSError or a ValueError, so `except (OSError, ValueError)` lets them through.
UNREADABLE_ANSWER = (http.client.IncompleteRead, http.client.LineTooLong)
UNREADABLE = ("its answer arrived damaged or was cut off (an antivirus that scans local traffic, "
              "like AVG or Avast, can cause this)")


def local_secret_headers() -> dict[str, str]:
    """The secret header from ``<app data>/run/local_secret`` (read each time: a relaunch
    writes a new one), or nothing before the launcher wrote it. Never put it in a URL or a log."""
    from frontend.settings import default_app_data_dir

    try:
        secret = (default_app_data_dir() / "run" / "local_secret").read_text(encoding="utf-8").strip()
    except OSError:
        return {}
    return {SECRET_HEADER: secret} if secret else {}


def _event_request(url: str, data: bytes) -> urllib.request.Request:
    headers = {"Content-Type": "application/json", **local_secret_headers()}
    return urllib.request.Request(url, data=data, headers=headers, method="POST")


def _sender() -> None:
    from frontend.settings import PANEL_LISTENER_PORT

    url = f"http://127.0.0.1:{PANEL_LISTENER_PORT - 1}/__panel_event"
    while True:
        batch = [_queue.get()]
        try:
            while len(batch) < 250:
                batch.append(_queue.get_nowait())
        except queue.Empty:
            pass
        try:
            data = json.dumps(batch, ensure_ascii=False).encode("utf-8")
            urllib.request.urlopen(_event_request(url, data), timeout=2.0).close()
        except Exception:  # noqa: BLE001 — Ducky closed or not listening yet: drop this batch
            pass


def push_ui_event(event: dict[str, Any]) -> None:
    """Send one UI event (``{"type": ...}``) to the windows; never blocks, drops when full."""
    global _started
    with _lock:
        if not _started:
            _started = True
            threading.Thread(target=_sender, name="plugin-ui-events", daemon=True).start()
    try:
        _queue.put_nowait(dict(event))
    except queue.Full:
        pass
