"""The Python window hands Ducky-Backend's methods to it (rust_forward)."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from backend.uefn_plugins.plugin_host.testing import host_patched
from frontend.duckyos_account import call_panel_method
from frontend.ui_web import rust_forward


@pytest.fixture
def backend():
    """A fake Ducky-Backend: list_folders answers, refuse_me refuses; the bodies it got."""
    got: list[tuple[str, dict]] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            name = self.path.rsplit("/", 1)[-1]
            got.append((name, body))
            reply, status = (
                {"ok": True, "result": [{"id": "f1", "args": body["args"]}]},
                200,
            )
            if name == "refuse_me":
                reply, status = {"ok": False, "error": "method not allowed"}, 403
            data = json.dumps(reply).encode()
            self.send_response(status)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    rust_forward.use(
        f"http://127.0.0.1:{server.server_address[1]}",
        frozenset({"list_folders", "refuse_me"}),
    )
    yield got
    rust_forward.use("", frozenset())
    server.shutdown()
    server.server_close()


def test_the_window_s_methods_reach_ducky_backend_and_the_rest_stay_on_python(backend):
    from frontend.ui_web.panel_api import PanelApi

    with (
        host_patched("plugins_ready", return_value=False),
        host_patched("ensure_plugins_loaded_async"),
    ):
        api = PanelApi()
    assert api.list_folders("proj") == [{"id": "f1", "args": ["proj"]}]
    assert backend == [("list_folders", {"args": ["proj"]})]
    # Not Ducky-Backend's: still the PanelApi's own method.
    assert getattr(api.get_key_status, "__self__", None) is api
    with pytest.raises(RuntimeError, match="method not allowed"):
        api.refuse_me()


def test_a_plugin_s_call_to_a_method_that_moved_to_rust_reaches_ducky_backend(backend, monkeypatch):
    # The plugin host: no window, Ducky-Backend named by DUCKY_BACKEND_ORIGIN, a fresh PanelApi per call.
    from backend.uefn_plugins.plugin_host import rust
    from frontend.ui_web.panel_api import PanelApi

    origin = rust_forward._origin
    rust_forward.use("", frozenset())
    api = object.__new__(PanelApi)
    with pytest.raises(AttributeError, match="remote_status"):
        api.remote_status()  # no backend named: still Python's own error
    monkeypatch.setenv(rust.ORIGIN_ENV, origin)
    assert api.remote_status() == [{"id": "f1", "args": []}]
    assert backend == [("remote_status", {"args": []})]
    with pytest.raises(AttributeError, match="no_such_method"):
        api.no_such_method()


def test_phone_and_http_calls_forward_arguments_by_name(backend):
    assert call_panel_method(object(), "list_folders", {"project": "p"}) == [
        {"id": "f1", "args": {"project": "p"}}
    ]
    assert backend[-1] == ("list_folders", {"args": {"project": "p"}})
    with pytest.raises(AttributeError):
        call_panel_method(object(), "not_a_method", [])


def test_the_names_are_the_ui_port_s_rust_routes(monkeypatch):
    monkeypatch.delenv("DUCKY_AGENT_RUNNER", raising=False)
    monkeypatch.delenv("DUCKY_UPDATER", raising=False)
    names = rust_forward.method_names(
        rust_forward.routes_folder(), ["window_text_focus"]
    )
    # rust_methods.txt, RUST_PATHS, and the turn calls Rust runs by default.
    assert {
        "list_folders",
        "get_appearance",
        "send_message",
        "get_app_update_status",
    } <= names
    assert "window_text_focus" not in names and "fonts" not in names
    monkeypatch.setenv("DUCKY_AGENT_RUNNER", "python")
    monkeypatch.setenv("DUCKY_UPDATER", "Python")
    names = rust_forward.method_names(rust_forward.routes_folder())
    assert not {"send_message", "cancel_agent", "get_app_update_status"} & names
    assert "list_folders" in names


def test_backend_events_reach_the_page_in_order_and_a_dropped_poll_reconnects():
    polls: list[str] = []
    events = [
        {"type": "agent_delta", "text": "Hel"},
        {"type": "ui_rpc_request", "request_id": "q1"},
    ]

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):  # noqa: N802
            polls.append(self.path)
            if len(polls) == 1:
                self.close_connection = True  # dropped: no answer at all
                return
            since = int(self.path.rsplit("since=", 1)[-1])
            data = json.dumps(
                {"cursor": 2, "events": events if since == 0 else [], "head": 0}
            ).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    got: list[dict] = []
    done = threading.Event()

    def page_push(event: dict) -> None:
        got.append(event)
        if len(got) == 2:
            done.set()

    stop = threading.Event()
    relay = threading.Thread(
        target=rust_forward.relay_events,
        args=(f"http://127.0.0.1:{server.server_address[1]}",),
        kwargs={"push": lambda: page_push, "stop": stop, "backoff_s": 0.01},
        daemon=True,
    )
    relay.start()
    try:
        assert done.wait(10)
        assert got == events
        # Dropped, read again from the start, then on from the cursor.
        while len(polls) < 3:
            threading.Event().wait(0.01)
        assert polls[:3] == [
            "/__panel_events?since=0",
            "/__panel_events?since=0",
            "/__panel_events?since=2",
        ]
    finally:
        stop.set()
        relay.join(5)
        server.shutdown()
        server.server_close()
    assert not relay.is_alive()
    assert got == events


def test_under_the_windows_launcher_nothing_starts(monkeypatch):
    monkeypatch.setenv(rust_forward.NATIVE_CHILD_ENV, "1")
    assert rust_forward.start() is False
    assert not rust_forward.serves("list_folders")
