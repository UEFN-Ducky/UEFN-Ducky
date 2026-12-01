"""Keys and the coding-agent list (``get_key_status``, ``has_any_api_key``, ``test_key``,
``list_coding_agents``) against ``panel_api_settings.py``. Rust forwards them to the plugin
host (``port_models::FORWARDED``), here this Python running ``ducky_app``. Temp app data,
made-up keys, no plugins: ``test_key`` names a gateway nobody installed, so nothing reaches
a provider."""

from __future__ import annotations

import sys
import time
from pathlib import Path

import pytest

from .parity_harness import plain
from .test_panel_chats_send import _skip_unless
from .test_port_models import state  # noqa: F401  (fixture)

APP = Path(__file__).resolve().parents[2]

CASES = [
    ("get_key_status", ()),
    ("has_any_api_key", ()),
    ("list_coding_agents", ()),
]


@pytest.fixture
def rust_host(monkeypatch, request):
    """``rust_store`` whose forwarded calls reach a plugin host."""
    monkeypatch.setenv("DUCKY_PLUGIN_PYTHON", sys.executable)
    monkeypatch.setenv("DUCKY_APP_DIR", str(APP))
    return request.getfixturevalue("rust_store")


@pytest.mark.parametrize(("method", "args"), CASES, ids=[c[0] for c in CASES])
def test_keys_and_agents_answer_alike(rust_host, python, state, method, args) -> None:  # noqa: F811
    _skip_unless(rust_host, method, *args)
    answers = []
    for call in (python.call, rust_host.call):
        state.reset()
        answer = plain(call(method, *args))
        # A process's first list answers "checking" while its CLI probe runs: compare done lists.
        deadline = time.monotonic() + 20
        while "'checking': True" in str(answer) and time.monotonic() < deadline:
            time.sleep(0.2)
            answer = plain(call(method, *args))
        answers.append(answer)
    assert answers[0] == answers[1]
    assert "plugin host is not running" not in str(answers[1])


def test_test_key_is_the_window_only_on_both_sides(rust_store) -> None:
    """``test_key`` is in Python's ``REMOTE_DENY``: Rust refuses it over HTTP (the window's
    call stays on Python), so only that refusal is compared."""
    from frontend.duckyos_account import REMOTE_DENY

    assert "test_key" in REMOTE_DENY
    assert plain(rust_store.call("test_key", "no-such-gateway", "sk-made-up", "", False)) == [403, {"ok": False, "error": "method not allowed"}]
