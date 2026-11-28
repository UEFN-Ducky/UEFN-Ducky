"""The small turn helpers: both backends dedupe a prompt's paste blocks, pick the slim
prompt, normalize a thinking effort and its menu, and check a run's mode the same way."""

from __future__ import annotations

import pytest

from backend.agent import local_slim, run_context, thinking_effort
from backend.agent.prompt_dedupe import dedupe_exact_blocks

_BIG = "A" * 80
_FENCE = "```py\n" + "x" * 80 + "\n```"
_TEXTS = [
    "", "one", f"{_BIG}\n\n{_BIG}", "ok\n\nok", f"{_FENCE}\n\n{_FENCE}", f"{_BIG}\r\n\r\n{_BIG}\r{_BIG}",
    f"intro\n{_BIG}\n\n\n\n{_BIG}\n  \n tail ", f"```\n\n{_BIG}\n\n{_BIG}\n```\n{_BIG}", "é" * 79 + "\n\n" + "é" * 79,
    f"```\nunclosed {_BIG}\n\n{_BIG}",
]
_SLIM = [
    ["ollama", None], [" OLLAMA ", None], ["", None], ["gw", {"slim_prompt": True}], ["gw", {"slim_prompt": 1}],
    ["gw", {"cache_mode": " Local "}], ["gw", {"cache_mode": None}], ["gw", {}], ["gw", None],
]
_EFFORTS = ["", "  ", "OFF", "none", "0", " High ", "xhigh"]
_MENUS = [
    None, {}, {"levels": []}, {"levels": "x"}, {"levels": [None, "low", {"id": ""}]},
    {"lo": "Quick", "levels": [{"id": "Low", "thinking_tokens": 1}, {"id": "low"}, {"id": "HIGH", "label": "H"}]},
    {"levels": [{"id": "off"}, {"id": "med"}], "hi": "Deep"},
    {"levels": [{"id": "Off", "thinking_tokens": None, "label": "No"}, {"id": 0}, {"id": 5}]},
    {"levels": [{"id": "off", "thinking_tokens": 3}]},
]
_MODES = ["agent", "ask", "plan", "Plan", "", 3]


def test_extras_match(rust_store, monkeypatch) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/extras", {
        "texts": _TEXTS, "slim": _SLIM, "efforts": _EFFORTS, "menus": _MENUS, "modes": _MODES,
    })
    assert status == 200, ours
    assert ours["texts"] == [dedupe_exact_blocks(t) for t in _TEXTS]
    slim = []
    for provider, reg in _SLIM:
        monkeypatch.setattr("backend.uefn_plugins.plugin_host.gateways.get_llm_provider_registration", lambda name, r=reg: r)
        slim.append(local_slim.provider_wants_local_slim(provider))
    assert ours["slim"] == slim
    assert ours["efforts"] == [thinking_effort.normalize_thinking_effort(e) for e in _EFFORTS]
    assert ours["menus"] == [thinking_effort.ensure_thinking_menu(m) for m in _MENUS]

    def valid(mode) -> bool:
        try:
            run_context.validate_mode(mode)
        except ValueError:
            return False
        return True

    assert ours["modes"] == [valid(m) for m in _MODES]


@pytest.mark.parametrize("min_chars", [1, 200])
def test_dedupe_min_chars(rust_store, min_chars) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/extras", {"texts": _TEXTS, "min_chars": min_chars})
    assert status == 200, ours
    assert ours["texts"] == [dedupe_exact_blocks(t, min_chars=min_chars) for t in _TEXTS]
