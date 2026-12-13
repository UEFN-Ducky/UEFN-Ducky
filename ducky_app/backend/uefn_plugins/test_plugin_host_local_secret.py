"""The plugin host's /__panel_event sender carries the launcher's local secret (S2.5)."""

from __future__ import annotations

from pathlib import Path

from backend.uefn_plugins.plugin_host import events


def _app_data(monkeypatch, tmp_path: Path, secret: str | None) -> None:
    monkeypatch.setattr("frontend.settings.default_app_data_dir", lambda: tmp_path)
    if secret is not None:
        (tmp_path / "run").mkdir()
        (tmp_path / "run" / "local_secret").write_text(secret + "\n", encoding="utf-8")


def test_a_published_event_carries_the_header(monkeypatch, tmp_path) -> None:
    _app_data(monkeypatch, tmp_path, "ab12")
    req = events._event_request("http://127.0.0.1:4200/__panel_event", b"[]")
    assert req.get_header("X-ducky-local-secret") == "ab12"
    assert req.get_header("Content-type") == "application/json"


def test_no_file_no_header(monkeypatch, tmp_path) -> None:
    _app_data(monkeypatch, tmp_path, None)
    assert events.local_secret_headers() == {}


def test_the_secret_is_in_no_log_line_or_url(monkeypatch, tmp_path) -> None:
    _app_data(monkeypatch, tmp_path, "ab12")
    req = events._event_request("http://127.0.0.1:4200/__panel_event", b"[]")
    assert "ab12" not in req.full_url and "ab12" not in repr(req)
