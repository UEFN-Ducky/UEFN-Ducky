"""Every call to the UEFN listener carries the launcher's local secret when there is one."""

from __future__ import annotations

from backend.bridge import client
from backend.uefn_plugins.plugin_host import events


def test_listener_headers_carry_the_local_secret(monkeypatch):
    monkeypatch.setattr(events, "local_secret_headers", lambda: {events.SECRET_HEADER: "s3cret"})
    headers = client._listener_headers(**{"X-Ducky-Listener": "1"})
    assert headers[events.SECRET_HEADER] == "s3cret"
    assert headers["X-Ducky-Listener"] == "1"


def test_no_secret_file_sends_no_secret_header(monkeypatch):
    monkeypatch.setattr(events, "local_secret_headers", lambda: {})
    assert events.SECRET_HEADER not in client._listener_headers()
