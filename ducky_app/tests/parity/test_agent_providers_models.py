"""A new chat's model: both backends resolve a profile's pick, the Default Model and the
fallbacks to the same model, and refuse a bad pick with the same words. What is installed
and offered is a made-up catalog; no CLI or provider is asked."""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any

import pytest

CATALOG = {
    "coding_agents": ["claude_code", "cursor", "codex", "gemini_cli"],
    "api_backends": ["openai", "anthropic", "ollama"],
    "agents": {
        "claude_code": {"models": ["claude-opus-5-5", "claude-sonnet-5-5", "auto"]},
        "codex": {"models": ["gpt-6.1-sol", "gpt-6-astra"], "logged_in": False},
        "cursor": {"models": ["composer-2.5", "auto"], "logged_in": True},
    },
    "api_models": {"openai": ["gpt-6.1-sol", "gpt-6-mini"], "anthropic": ["claude-opus-5-5"], "ollama": []},
    "aliases": {"cursor": {"default": "auto"}},
    "fallbacks": [{"provider": "ghost", "model": "x", "visible": True}, {"provider": "openai", "model": "gpt-9", "visible": True}],
}
NO_FALLBACK = {**CATALOG, "fallbacks": [{"provider": "anthropic", "model": "claude-opus-5-5", "visible": False}]}

FAVORITES = (
    None, [], [""], ["claude_code:claude-opus-5-5"], ["Claude-Code:claude-sonnet-5-5"], ["claude_code:gone"], ["claude_code"],
    ["cursor:default"], ["cursor: composer-2.5 "], ["codex:gpt-6-astra"], ["gemini_cli:gemini-3.5-pro"], ["gpt-6.1-sol"],
    ["claude-opus-5-5"], ["composer-2.5"], ["nowhere-model"], ["openai:gpt-6-mini"], ["openai:gpt-1"], ["ollama:llama9"],
    ["anthropic:default"], ["unknown:model"], [0, "openai:gpt-6-mini"], ["  ", "claude_code:auto"], "openai:gpt-6-mini", ["a:b:c"],
)  # fmt: skip
DEFAULTS = ("", "openai:gpt-6-mini", "claude_code:claude-old", "cursor", "gemini_cli:x", "openai:gpt-1", "bare-id", " anthropic:claude-opus-5-5 ")


def _python(monkeypatch, catalog: dict) -> Any:
    from backend.uefn_plugins.plugin_host import gateways
    from frontend import favorite_models as fm

    agents = set(catalog["coding_agents"])

    def agent_models(_settings: Any, backend: str = "", signed_in_only: bool = False) -> dict[str, set[str]]:
        return {
            aid: set(info["models"])
            for aid, info in catalog["agents"].items()
            if aid in agents and not (signed_in_only and info.get("logged_in") is False)
        }

    def registration(aid: str) -> dict:
        names = catalog["aliases"].get(aid)
        return {"normalize_model": lambda model: names.get(model, model)} if names else {}

    fallbacks = {row["provider"]: row for row in catalog["fallbacks"]}
    monkeypatch.setattr(fm, "coding_agent_backends", lambda: frozenset(agents))
    monkeypatch.setattr(fm, "api_backends", lambda: frozenset(catalog["api_backends"]))
    monkeypatch.setattr(fm, "_available_agent_models", agent_models)
    monkeypatch.setattr(fm, "_available_api_models", lambda: {p: set(ids) for p, ids in catalog["api_models"].items()})
    monkeypatch.setattr(gateways, "get_coding_agent_registration", registration)
    monkeypatch.setattr(gateways, "registered_providers", lambda: list(fallbacks))
    monkeypatch.setattr(gateways, "provider_option", lambda p, name: fallbacks.get(p, {}).get("model") if name == "fallback_model" else None)
    monkeypatch.setattr(gateways, "provider_visible", lambda p: bool(fallbacks.get(p, {}).get("visible")))
    return fm


def _row(result: Any) -> dict:
    from frontend.favorite_models import ResolveOk

    if isinstance(result, ResolveOk):
        return {"ok": True, "coding_agent": result.coding_agent, "model": result.model, "provider": result.provider,
                "selection": result.selection.qualified}  # fmt: skip
    return {"ok": False, "code": result.code, "message": result.message, "requested": result.requested, "from_default": result.from_default}


@pytest.mark.parametrize("catalog", [CATALOG, NO_FALLBACK], ids=["fallback", "no-fallback"])
@pytest.mark.parametrize("keep_agent", [False, True])
def test_a_new_chat_resolves_the_same_model(rust_store, monkeypatch, catalog, keep_agent) -> None:
    fm = _python(monkeypatch, catalog)
    seen = 0
    for default in DEFAULTS:
        settings = SimpleNamespace(default_model=default)
        choice, why = fm.chat_model_choice(settings, keep_agent=keep_agent)
        for favorites in FAVORITES:
            strict = fm.resolve_model_strict(favorites, settings)
            theirs = {
                "ok": True, "strict": _row(strict), "create": _row(fm.allow_create_without_model(strict)),
                "choice": _row(choice) if choice else None, "choice_error": why,
            }  # fmt: skip
            body = {"catalog": catalog, "favorite_models": favorites, "default_model": default, "keep_agent": keep_agent}
            status, ours = rust_store.request("/__rs/providers/models", body)
            assert status == 200 and ours == theirs, f"{favorites!r} / {default!r}:\n rust   {ours}\n python {theirs}"
            seen += 1
    assert seen == len(DEFAULTS) * len(FAVORITES)


def test_the_cases_the_spec_names(rust_store, monkeypatch) -> None:
    """A blank chat takes the Default Model; a profile's own model wins; a bad explicit
    model is refused with Python's message."""
    fm = _python(monkeypatch, CATALOG)

    def ours(favorites: Any, default: str) -> dict:
        body = {"catalog": CATALOG, "favorite_models": favorites, "default_model": default, "keep_agent": False}
        return rust_store.request("/__rs/providers/models", body)[1]

    blank = ours(None, "openai:gpt-6-mini")["create"]
    assert (blank["provider"], blank["model"]) == ("openai", "gpt-6-mini")
    assert ours(["claude_code:claude-opus-5-5"], "openai:gpt-6-mini")["strict"]["coding_agent"] == "claude_code"
    bad = ours(["openai:gpt-1"], "openai:gpt-6-mini")["create"]
    python = fm.resolve_model_strict(["openai:gpt-1"], SimpleNamespace(default_model="openai:gpt-6-mini"))
    assert bad["ok"] is False and bad["message"] == python.message
    # A Default Model no longer offered still opens the chat, with no model.
    assert ours(None, "openai:gpt-1")["create"] == {"ok": True, "coding_agent": "ducky", "model": "", "provider": "", "selection": ":"}
