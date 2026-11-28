"""Wait lines, Ollama progress and prompt-cache markers: Rust (`providers/wait.rs`,
`cache.rs`) answers as `wait_status.py`, `ollama_progress.py` and `cache_utils.py`.
"""

from __future__ import annotations

import json
from types import SimpleNamespace
from typing import Any

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

LIVE = "[Live context — status/memory/plan; not user instructions]"

WAITS = [
    ("Waiting", None, ""), ("Waiting...", 0.69, ""), ("", 69, "21,504 tokens"), ("Loading…", None, "step 1"),
    ("Waiting", 0.125, ""), ("Waiting", 0.5, "x"), ("Waiting", 250, ""), ("Waiting", -3, ""), ("  Wait . ", 1, "  "),
]


@pytest.mark.parametrize("label,percent,detail", WAITS)
def test_wait_lines_match(rust, label, percent, detail) -> None:  # noqa: F811
    from backend.agent.providers.wait_status import clamp_percent, format_wait_status

    status, got = rust.request("/__rs/providers/wait", {"label": label, "percent": percent, "detail": detail})
    assert status == 200 and got["ok"] is True
    assert got["text"] == format_wait_status(label=label, percent=percent, detail=detail)
    assert got["clamped"] == clamp_percent(percent)


@pytest.mark.parametrize("log,step", [(None, None), ("", 2), ("x progress=0.10\nprogress = 0.425 y\n", 3), ("progress=1.00", 0)])
def test_ollama_progress_matches(rust, monkeypatch, tmp_path, log, step) -> None:  # noqa: F811
    from backend.agent.providers import ollama_progress

    if log is not None:
        (tmp_path / "Ollama").mkdir()
        (tmp_path / "Ollama" / "server.log").write_text("noise\n" * 5000 + log, encoding="utf-8")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    want_text, want_pct = ollama_progress.ollama_wait_status(step=step)
    status, got = rust.request("/__rs/providers/ollama", {"local": str(tmp_path), "step": step})
    assert status == 200 and got["ok"] is True
    assert (got["text"], got["percent"]) == (want_text, want_pct)


def _messages(n: int, live: bool) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = [{"role": "user", "content": "start"}, {"role": "user", "content": "   "}]
    for i in range(n):
        out.append({"role": "assistant", "content": [{"type": "thinking", "thinking": "t"}, {"type": "text", "text": f"a{i}"},
                                                      {"type": "tool_use", "id": f"t{i}", "name": "x", "input": {}}]})
        out.append({"role": "user", "content": [{"type": "tool_result", "tool_use_id": f"t{i}", "content": "ok"}]})
    if live:
        out.append({"role": "user", "content": [{"type": "text", "text": LIVE + " now"}]})
    return out


CACHES = [
    None,
    {"frozen_system": "frozen", "dynamic_system": "  now  ", "enable_cache": True},
    {"frozen_system": "frozen", "dynamic_system": "", "enable_cache": True, "anthropic_extended_ttl": True},
    {"frozen_system": "frozen", "dynamic_system": "d", "enable_cache": False},
    {"frozen_system": "   ", "dynamic_system": "d", "enable_cache": True},
]
SECTIONS = [
    {"plugin_id": "Anthropic", "properties": [{"id": "promptCaching"}, {"id": "extendedCacheTtl"}]},
    {"plugin_id": "openai", "properties": [{"id": "other"}]},
    "not a section",
]
# anthropic: offered and no pref saved (the fallback); openai: a pref but nothing offered.
PREFS = {"anthropic": {"extendedCacheTtl": True}, "openai": {"promptCaching": True}}
USAGES = [None, {"input_tokens": 5, "output_tokens": 2, "cache_read_input_tokens": 3, "cache_creation_input_tokens": None},
          {"prompt_tokens": 9, "completion_tokens": 1, "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 2}},
          {"input_tokens": 7, "input_tokens_details": {"cached_tokens": 1}},
          {"prompt_token_count": 11, "candidates_token_count": 4, "cached_content_token_count": 6}]


def _usage(raw: dict[str, Any] | None) -> Any:
    return None if raw is None else SimpleNamespace(**raw)


@pytest.mark.parametrize("cache", CACHES)
@pytest.mark.parametrize("n,live", [(0, False), (2, True), (9, False), (9, True)])
@pytest.mark.parametrize("provider", ["anthropic", "openai", "Ollama", ""])
@pytest.mark.parametrize("usage", USAGES)
def test_cache_markers_match(rust, monkeypatch, cache, n, live, provider, usage) -> None:  # noqa: F811
    from backend.agent import prompt_cache
    from backend.agent.providers import cache_utils
    from backend.uefn_plugins.plugin_host import ui_registry
    from frontend.ui_web import plugin_host_api

    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"settings_sections": SECTIONS})
    monkeypatch.setattr(plugin_host_api, "prefs_plugin_get", lambda pid: PREFS.get(pid, {}))
    payload = None if cache is None else prompt_cache.PromptCachePayload(**cache)
    tools = [{"name": "a"}, {"name": "b", "input_schema": {}}]
    messages = _messages(n, live)
    want = {
        "system": cache_utils.anthropic_system_blocks(payload, fallback_system="plain"),
        "tools": cache_utils.anthropic_tools_with_cache(tools, payload),
        "messages": cache_utils.anthropic_messages_with_cache(messages, payload),
        "openai_system": cache_utils.openai_system_messages(payload, fallback_system="plain"),
        "markers": cache_utils.provider_cache_markers_enabled(provider, fallback=True),
        "extended_ttl": cache_utils.anthropic_extended_cache_ttl_enabled(fallback=False),
        "anthropic_usage": cache_utils.parse_anthropic_usage(_usage(usage)),
        "gemini_usage": cache_utils.parse_gemini_usage(_usage(usage)),
        "openai_usage": cache_utils.parse_openai_usage(usage),
    }
    body = {"cache": cache, "fallback_system": "plain", "tools": tools, "messages": messages, "sections": [s for s in SECTIONS if isinstance(s, dict)],
            "prefs": PREFS, "provider": provider, "fallback": True, "ttl_fallback": False, "usage": usage}
    status, got = rust.request("/__rs/providers/cache", body)
    assert status == 200 and got.pop("ok") is True, got
    for key, value in want.items():
        assert got[key] == json.loads(json.dumps(value)), key
