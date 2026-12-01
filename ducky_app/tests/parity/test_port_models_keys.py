"""Keys and the coding-agent list (``get_key_status``, ``has_any_api_key``, ``test_key``,
``list_coding_agents``) against ``panel_api_settings.py``. Rust forwards them to the plugin
host (``port_models::FORWARDED``). Temp app data, made-up keys, no plugins: ``test_key``
names a gateway nobody installed, so nothing reaches a provider."""

from __future__ import annotations

import pytest

from .parity_harness import plain
from .test_panel_chats_send import _skip_unless
from .test_port_models import state  # noqa: F401  (fixture)

_HOST = (
    "plugin_host/panel_methods.py does not answer these names yet: Rust's forward gets "
    "'unknown method' (or no host in the harness)"
)

CASES = [
    ("get_key_status", ()),
    ("has_any_api_key", ()),
    ("test_key", ("no-such-gateway", "sk-made-up", "", False)),
    ("list_coding_agents", ()),
]


@pytest.mark.xfail(reason=_HOST, strict=False)
@pytest.mark.parametrize(("method", "args"), CASES, ids=[c[0] for c in CASES])
def test_keys_and_agents_answer_alike(python, rust_store, state, method, args) -> None:  # noqa: F811
    _skip_unless(rust_store, method, *args)
    answers = []
    for call in (python.call, rust_store.call):
        state.reset()
        answers.append(plain(call(method, *args)))
    assert answers[0] == answers[1]
