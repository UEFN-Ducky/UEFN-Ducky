"""Ducky's own Python callers send the launcher's local secret (S2.5e).

Each caller's request to Ducky's local ports carries ``local_secret_headers()``
(``plugin_host/events.py``, ``<app data>/run/local_secret``); with no file it sends no
header and raises nothing.
"""

from __future__ import annotations

import ast
import io
import json
from pathlib import Path

import pytest

from backend.panel import rpc

_APP = Path(__file__).resolve().parents[2]  # ducky_app/

# rpc.py and plugin_host/events.py build their URL outside the requesting function:
# their own runtime tests below and in test_plugin_host_local_secret.py cover them.
CALLERS = [
    "backend/agent/a2a_broker.py",
    "backend/agent/a2a_client.py",
    "backend/tools/core/sandbox_tools.py",
    "backend/tools/core/self_care_tools.py",
    "backend/tools/panel/ducky_panel.py",
    "backend/tools/panel/ducky_panel_terminal.py",
    "backend/tools/panel/panel_appearance.py",
    "backend/tools/panel/panel_ui.py",
    "backend/uefn_plugins/plugin_host/rust.py",
    "backend/uefn_plugins/store.py",
    "frontend/open_files.py",
    "frontend/shared_mcp_adapter.py",
    "frontend/ui_web/agent_turns/push.py",
]

_SECRET_CALLS = {"local_secret_headers", "_secret_headers"}


def _names(node: ast.AST) -> set[str]:
    return {n.func.id if isinstance(n.func, ast.Name) else n.func.attr for n in ast.walk(node)
            if isinstance(n, ast.Call) and isinstance(n.func, (ast.Name, ast.Attribute))}


def _targets_ducky(fn: ast.AST) -> bool:
    """The function names one of Ducky's own local paths (or the event URL helper)."""
    texts = [n.value for n in ast.walk(fn) if isinstance(n, ast.Constant) and isinstance(n.value, str)]
    return any("/__panel" in t for t in texts) or "_panel_event_url" in _names(fn)


def _requesting_functions(path: Path) -> list[ast.FunctionDef]:
    tree = ast.parse(path.read_text(encoding="utf-8"))
    fns = [n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef | ast.AsyncFunctionDef)]
    # The innermost function that builds a urllib Request.
    building = [f for f in fns if "Request" in {c for c in _names(f)} and _targets_ducky(f)]
    return [f for f in building if not any(g is not f and g in building and g in ast.walk(f) for g in building)]


@pytest.mark.parametrize("caller", CALLERS)
def test_each_caller_sends_the_header_when_the_file_exists(caller: str) -> None:
    fns = _requesting_functions(_APP / caller)
    assert fns, f"{caller}: no request to Ducky's own ports found (moved? update CALLERS)"
    for fn in fns:
        assert _names(fn) & _SECRET_CALLS, f"{caller}:{fn.lineno} {fn.name} sends no local secret header"


class _Reply(io.BytesIO):
    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        return False


def _capture(monkeypatch) -> list:
    sent: list = []

    def urlopen(req, timeout=None):
        sent.append(req)
        return _Reply(json.dumps({"ok": True}).encode())

    monkeypatch.setattr(rpc.urllib.request, "urlopen", urlopen)
    return sent


def _app_data(monkeypatch, tmp_path: Path, secret: str | None) -> None:
    monkeypatch.setattr("frontend.settings.default_app_data_dir", lambda: tmp_path)
    if secret is not None:
        (tmp_path / "run").mkdir()
        (tmp_path / "run" / "local_secret").write_text(secret, encoding="utf-8")


def test_rpc_call_carries_the_header(monkeypatch, tmp_path) -> None:
    _app_data(monkeypatch, tmp_path, "ab12")
    sent = _capture(monkeypatch)
    rpc._http("POST", "http://127.0.0.1:4200/__panel_rpc", b"{}", 1.0)
    assert sent[0].get_header("X-ducky-local-secret") == "ab12"
    assert "ab12" not in sent[0].full_url


def test_no_header_and_no_error_without_the_file(monkeypatch, tmp_path) -> None:
    _app_data(monkeypatch, tmp_path, None)
    sent = _capture(monkeypatch)
    rpc._http("POST", "http://127.0.0.1:4200/__panel_rpc", b"{}", 1.0)
    assert sent[0].get_header("X-ducky-local-secret") is None
