"""owned_ports counts the programs Ducky-Backend launched, not only Python's own."""

from __future__ import annotations

from backend.sandbox import service
from backend.uefn_plugins.plugin_host import rust


def test_rust_launched_programs_count(monkeypatch) -> None:
    asked = []
    monkeypatch.setattr(rust, "origin", lambda: "http://127.0.0.1:1")
    monkeypatch.setattr(rust, "call", lambda name, args, **_: asked.append((name, args)) or {"ok": True, "ports": [58132, 58133]})
    assert {58132, 58133} <= service.owned_ports("chat-1")
    assert asked == [("sandbox_call", {"name": "ports", "args": {"conv_id": "chat-1"}})]


def test_no_backend_or_a_failing_one_adds_nothing(monkeypatch) -> None:
    monkeypatch.setattr(rust, "origin", lambda: "")
    assert service._rust_owned_ports("chat-1") == set()
    monkeypatch.setattr(rust, "origin", lambda: "http://127.0.0.1:1")

    def boom(*_a, **_k):
        raise RuntimeError("down")

    monkeypatch.setattr(rust, "call", boom)
    assert service._rust_owned_ports("chat-1") == set()
