"""The plugin API helpers moved into the plugin host: the Allowed models file from both
backends (``plugins/model_gate.rs``; skips until the backend serves
``/__rs/plugins/model_gate/...``), and the sidecar's nested-tool storage hook, with fakes."""

from __future__ import annotations

from pathlib import Path

import pytest

from backend.uefn_plugins.plugin_host import model_gate as mg


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/model_gate/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/model_gate yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def test_a_list_saved_by_one_reads_the_same_from_the_other(rust_store) -> None:
    saved = _rust(rust_store, "set_allowed_models", plugin_id=" Forge ", models=[" a/m1 ", "a/m1", None, "", "m2", 5])
    assert saved == mg.set_allowed_models("other", [" a/m1 ", "a/m1", None, "", "m2", 5])
    assert mg.allowed_models("forge") == saved == ["a/m1", "m2", "5"]
    mg.set_allowed_models("notes", ["openai/gpt-5"])
    assert _rust(rust_store, "allowed_models", plugin_id="NOTES") == ["openai/gpt-5"]
    for plugin, model in (("forge", "m1"), ("notes", "gpt-5"), ("notes", "gpt-5-mini"), ("gone", "m1")):
        assert _rust(rust_store, "model_allowed", plugin_id=plugin, model=model) == mg.model_allowed(plugin, model)
    assert _rust(rust_store, "set_allowed_models", plugin_id="forge", models=[]) == []
    assert mg.allowed_models("forge") == [] and mg.allowed_models("notes") == ["openai/gpt-5"]


@pytest.mark.parametrize("a,b", [("anthropic/claude-opus-5-5", "Claude-Opus-5-5"), ("gpt-5", "gpt-5-mini"), ("", "")])
def test_models_match_the_same(rust_store, a, b) -> None:
    assert _rust(rust_store, "same_model", a=a, b=b) == mg._same_model(a, b)


def test_old_paths_reach_the_plugin_host() -> None:
    from backend.uefn_plugins import asset_packs, auto_storage, model_gate
    from backend.uefn_plugins.plugin_host import asset_packs as new_packs, auto_storage as new_storage

    assert model_gate is mg and auto_storage is new_storage and asset_packs is new_packs
    assert all(Path(m.__file__).parent.name == "plugin_host" for m in (mg, new_storage, new_packs))


def test_the_sidecar_hands_a_nested_tool_answer_to_auto_storage(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import auto_storage, panel_methods

    seen: list[tuple] = []
    monkeypatch.setattr(auto_storage, "after_nested_tool", lambda *args: seen.append(args))
    answer = panel_methods.auto_storage_after_nested_tool("blender", "render", {"path": "C:/x.png"}, "12.5")
    assert answer == {"ok": True} and seen == [("blender", "render", {"path": "C:/x.png"}, 12.5)]
    assert "auto_storage_after_nested_tool" in panel_methods.METHODS

    def _boom(*_args):
        raise RuntimeError("disk full")

    monkeypatch.setattr(auto_storage, "after_nested_tool", _boom)
    assert panel_methods.auto_storage_after_nested_tool("blender", "render") == {"ok": False, "error": "disk full"}
