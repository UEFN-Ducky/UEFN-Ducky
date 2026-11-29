"""Model and backend capabilities: both backends read the same flags from the listed
models, agree on which backends can run a one-shot completion, and refuse a destructive
call without a yes."""

from __future__ import annotations

from backend.agent import batch_backends, model_capabilities as caps, model_fetch, providers
from backend.agent.toolsets.destructive import allow_destructive_execution
from backend.uefn_plugins.plugin_host import gateways

_MODELS = {
    "Anthropic": [{"id": "claude-x", "supports_vision": True, "supports_tools": True}, {"id": "plain"}],
    "openai": [{"id": "gpt", "supports_web_search": True, "supports_tools": False}],
}
_QUERIES = [["anthropic", "claude-x"], [" ANTHROPIC ", " claude-x "], ["anthropic", "plain"], ["openai", "gpt"],
            ["openai", "missing"], ["", "gpt"], ["openai", ""]]
_GATEWAYS = ["openai_compat", "kimi"]
_REGISTRATIONS = {"claude": {"complete_one_shot": True}, "codex": {"supports_batch_complete": True}, "cursor": {"supports_batch_complete": False}}
_BACKENDS = ["", "  ", "ducky", "DUCKY", "openai-compat", "Kimi", "claude", "codex", "cursor", "nobody"]
_APPROVALS = [[[], None], [[], False], [["shutdown"], None], [["shutdown"], True], [["shutdown"], False]]


def test_capabilities_match(rust_store, monkeypatch) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/capabilities", {
        "models": _MODELS, "queries": _QUERIES, "gateways": _GATEWAYS, "registrations": _REGISTRATIONS,
        "backends": _BACKENDS, "approvals": _APPROVALS,
    })
    assert status == 200, ours

    cache = {(p.strip().lower(), row["id"]): model_fetch.model_info_from_row(row) for p, rows in _MODELS.items() for row in rows}
    monkeypatch.setattr(model_fetch, "_CAPABILITY_CACHE", cache)
    assert ours["caps"] == [
        [caps.supports_vision(p, m), caps.supports_tools(p, m), caps.supports_web_search(p, m), caps.model_in_cache(p, m)]
        for p, m in _QUERIES
    ]

    monkeypatch.setattr(providers, "gateway_providers", lambda: tuple(_GATEWAYS))
    monkeypatch.setattr(gateways, "get_coding_agent_registration", lambda name: _REGISTRATIONS.get(name))
    assert ours["batch"] == [batch_backends.supports_batch_complete(b) for b in _BACKENDS]

    assert ours["destructive"] == [
        allow_destructive_execution(pending, None if answer is None else (lambda _p, a=answer: a)) for pending, answer in _APPROVALS
    ]
