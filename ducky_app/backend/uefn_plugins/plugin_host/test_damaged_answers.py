"""Ducky's own local calls when an antivirus damages the answers (AVG, Dec 2026): the header
says ``Transfer-Encoding: chunked`` and the body is not. The other side got the request, so
nobody may hear "not open" or "not running", and no call may run twice for it."""

from __future__ import annotations

import contextlib
import json
import logging
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest


@pytest.fixture(params=["small", "big"])
def damaged(request):
    """A local program whose answers arrive damaged: its port and the paths it was asked."""
    asked: list[str] = []
    # Past 64 KB without a line end, http.client gives up on the "chunk size" with another error.
    filler = "x" * (100_000 if request.param == "big" else 10)

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802 - http.server's name
            self.rfile.read(int(self.headers["Content-Length"]))
            asked.append(self.path)
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            self.wfile.write(json.dumps({"ok": True, "result": {"ok": True, "filler": filler}}).encode())

        def log_message(self, *_a):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server.server_port, asked
    server.shutdown()
    server.server_close()


def _true_words(said: str) -> None:
    assert "arrived damaged" in said and "AVG" in said, said
    for wrong in ("not open", "not running", "unavailable", "isn't answering", "did not answer"):
        assert wrong not in said, said


def test_the_panel_is_open_and_may_have_acted(damaged, monkeypatch) -> None:
    from backend.panel import rpc

    port, asked = damaged
    monkeypatch.setattr(rpc, "_RPC_URL", f"http://127.0.0.1:{port}/__panel_rpc")
    out = rpc.panel_rpc("navigate", {}, timeout=5)
    _true_words(out["error"])
    assert out["timed_out"] is True and len(asked) == 1


def test_a_panel_method_of_the_plugin_host(damaged) -> None:
    from backend.uefn_plugins.plugin_host import rust

    port, asked = damaged
    with pytest.raises(RuntimeError) as why:
        rust.call("get_key_status", at=f"http://127.0.0.1:{port}")
    _true_words(str(why.value))
    assert len(asked) == 1


def test_the_window_broker_got_the_message(damaged, monkeypatch) -> None:
    from backend.agent import a2a_client
    from frontend import settings
    from frontend.ui_web.agent_turns import push

    port, asked = damaged
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", port + 1)
    monkeypatch.setattr(push, "get_panel_push", lambda: None)
    with pytest.raises(RuntimeError) as why:
        a2a_client.stats()
    _true_words(str(why.value))
    assert len(asked) == 1


def test_the_windows_terminal_and_appearance(damaged, monkeypatch) -> None:
    from backend.tools.panel import ducky_panel_terminal, panel_appearance

    port, _ = damaged
    monkeypatch.setattr(ducky_panel_terminal, "PANEL_LISTENER_PORT", port + 1)
    monkeypatch.setattr(panel_appearance, "PANEL_LISTENER_PORT", port + 1)
    out = ducky_panel_terminal._PanelTerminalManager()._call("terminal_list", {})
    assert out["ok"] is False
    _true_words(out["error"])
    with pytest.raises(RuntimeError) as why:
        panel_appearance._window("get_theme")
    _true_words(str(why.value))


def test_a_run_the_window_took_is_not_run_here_too(damaged, monkeypatch) -> None:
    from frontend.ui_web.agent_turns import push

    port, asked = damaged
    monkeypatch.setattr(push, "PANEL_LISTENER_PORT", port + 1)
    # None would mean "no window: run it in this process".
    assert push._post_panel_run({"conv_id": "c"}, http_timeout=5) == {"_delegation_timeout": True}
    assert len(asked) == 1


def test_uefn_ran_the_command(damaged, monkeypatch) -> None:
    from backend.bridge import bridge_version, client
    from backend.tools.core import uefn_modal

    port, asked = damaged
    monkeypatch.setattr(client, "_uefn_closed", lambda: False)
    monkeypatch.setattr(bridge_version, "ensure_current", lambda *_a, **_k: None)
    monkeypatch.setattr(uefn_modal, "save_modal_watchdog", lambda *_a, **_k: contextlib.nullcontext())
    with pytest.raises(RuntimeError) as why:
        client._post_json_locked(port, "spawn_actor", {}, timeout=5)
    _true_words(str(why.value))
    assert "may have run" in str(why.value) and len(asked) == 1


def test_an_agents_adapter_goes_on(damaged, monkeypatch) -> None:
    from frontend import shared_mcp_adapter

    port, _ = damaged
    monkeypatch.setattr(shared_mcp_adapter, "_panel_port", lambda: port)
    assert shared_mcp_adapter._ask_app_to_start() is False


def test_a_plugin_install_says_the_app_may_keep_the_old_copy(damaged, monkeypatch, caplog) -> None:
    from backend.uefn_plugins import store
    from frontend import settings

    port, _ = damaged
    monkeypatch.setattr(settings, "app_listener_ports", lambda: [port + 1])
    with caplog.at_level(logging.WARNING):
        store._reload_in_app_process("some-plugin")
        deadline = time.monotonic() + 10
        while not caplog.records and time.monotonic() < deadline:
            time.sleep(0.02)
    _true_words(caplog.text)
