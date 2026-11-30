"""The `uefn` plugin tools ported to ``src/tools_ext`` against their Python bodies: the params
each sends to a stand-in listener and the text it answers.

Only a stand-in listener on 127.0.0.1 is reached, never a running UEFN or a real island.
"""

from __future__ import annotations

import pytest

from .parity_harness import RustBackend, backend_exe
from .test_bridge import FakeListener
from .test_uefntools import PythonTools, _same


class RustExtTools:
    def __init__(self, backend: RustBackend, listener: FakeListener) -> None:
        self.backend, self.port = backend, listener.port

    def call(self, name: str, args: dict) -> str:
        status, reply = self.backend.request(f"/__rs/tools_ext/call/{name}", {"args": args, "port": self.port})
        assert status == 200, reply
        assert "error" not in reply, reply
        return reply["content"][0]["text"]

    def probe(self, what: str, body: dict) -> dict:
        status, reply = self.backend.request(f"/__rs/tools_ext/probe/{what}", body)
        assert status == 200, reply
        return reply

    def close(self) -> None:
        self.backend.close()


@pytest.fixture
def listener():
    fake = FakeListener()
    yield fake
    fake.close()


@pytest.fixture
def rust_exe():
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    return exe


@pytest.fixture
def both(monkeypatch, tmp_path, listener, rust_exe):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    python, rust = PythonTools(monkeypatch, listener), RustExtTools(RustBackend(rust_exe), listener)
    yield python, rust
    listener.release.set()
    python.close()
    rust.close()


@pytest.mark.parametrize("name,args", [
    # get_project_info / get_level_info are tools_uefn's Simple table (test_uefntools).
    ("list_assets", {}),
    ("list_assets", {"directory": "/Game/Props", "recursive": False, "limit": None, "fields": ["name"]}),
    ("list_assets", {"directory": "/Fortnite/"}),
    ("search_assets", {"search": "Wall"}),
    ("search_assets", {"directory": "/fortnite/Props", "pretty": True}),
    ("search_assets", {"class_name": "StaticMesh", "offset": 5, "limit": 3, "fields": []}),
    # No island picked in either backend's settings: the stand-in's answer, no Lore step.
    ("delete_asset", {"asset_path": "/Game/Props/SM_Crate"}),
    ("delete_project_folder", {"directory": "/Isle/Characters/Foo", "pretty": True}),
    # The stand-in names no island: each refuses before any Lore call.
    ("revision_push", {"description": "  "}),
    ("revision_push", {"description": "Level pass"}),
    ("revision_pull", {"force": True}),
    # Verse @editable tools: the stand-in answers no error, so the build retry passes through.
    ("get_verse_editables", {"actor_path": "Wallet"}),
    ("get_verse_editables", {"actor_path": "Wallet", "include_wiring_hints": False, "pretty": True}),
    ("inspect_verse_device", {"actor_path": "Wallet"}),
    ("set_verse_editable", {"actor_path": "Wallet", "field": "Target", "target_path": "Button1"}),
    ("set_verse_editable", {"actor_path": "Wallet", "field": "BaseName", "value": "North"}),
    ("set_verse_editable", {"actor_path": "Wallet", "field": "Score", "value": 0}),
    ("set_verse_texture_icon", {"actor_path": "Wallet", "icon_field": "CurrencyIcon", "texture_path": "T_Gold"}),
    ("set_verse_texture_icon", {"actor_path": "Wallet", "icon_field": "Icon", "texture_path": "T_Gold", "array_field": "Rows", "entry_index": 2}),
    ("wire_verse_device_ref", {"actor_path": "Wallet", "field": "NPCSpawner1", "target_path": "Spawner"}),
    ("wire_verse_device_array", {"actor_path": "Wallet", "field": "Props", "target_paths": ["P1", "P2"], "replace": True}),
    ("wire_verse_device_array", {"actor_path": "Wallet", "field": "Props", "target_path": "P0", "target_paths": ["P1"]}),
    ("wire_verse_device_array", {"actor_path": "Wallet", "field": "Props", "replace": True}),
    ("wire_verse_prop_assets", {"actor_path": "Wallet", "field": "Assets", "asset_path": "/Game/Props/SM_Crate.SM_Crate_C"}),
    ("set_currency_config_entries", {"actor_path": "Wallet", "entries": [{"name": "Gold", "display_order": 0}]}),
    ("set_currency_config_entries", {"actor_path": "Wallet", "count": 3}),
    ("resize_verse_array", {"actor_path": "Wallet", "array_field": "Rows", "count": 4}),
    ("patch_verse_array_entry", {"actor_path": "Wallet", "array_field": "Rows", "index": 1, "properties": {"CurrencyName": "Gold"}}),
    ("add_verse_field", {"widget_path": "/Isle/UI/UW_Hud", "field_name": "Score", "field_type": "int"}),
    ("add_verse_field", {"widget_path": "/Isle/UI/UW_Hud", "field_name": "Clicked", "field_type": "event", "event_parameters": ["int"], "mutable": False}),
    ("edit_verse_field", {"widget_path": "/Isle/UI/UW_Hud", "field_name": "Score"}),
    ("edit_verse_field", {"widget_path": "/Isle/UI/UW_Hud", "field_name": "Score", "default_value": "", "mutable": True, "event_parameters": [], "new_name": "Points"}),
    ("instantiate_prefab", {"prefab_path": "/Isle/Prefabs/EP_Sun"}),
    ("instantiate_prefab", {"prefab_path": "/Isle/Prefabs/EP_Sun", "name": "Sun", "translation": [100, 0, 50]}),
    ("instantiate_prefab", {"prefab_path": "/Isle/Prefabs/EP_Sun", "translation": {"X": 1, "Y": 2, "Z": 3}}),
    ("instantiate_prefab", {"prefab_path": "/Isle/Prefabs/EP_Sun", "translation": {"a": 1}}),
    # The stand-in returns no path: both answer the failed capture, no file is waited for.
    ("take_high_res_screenshot", {}),
    # Refused before any window is looked at.
    ("fortnite_client_move", {"key": "Q"}),
    ("fortnite_client_move", {"key": " w ", "seconds": 5}),
])
def test_sends_and_answers_as_python(both, listener, name, args) -> None:
    _same(both, listener, name, args)


@pytest.fixture
def no_ai_key(monkeypatch):
    monkeypatch.delenv("ANTHROPIC_API_KEY", raising=False)


def test_ai_generate_python_without_a_key_says_how(no_ai_key, both, listener) -> None:
    _same(both, listener, "ai_generate_python", {"goal": "list the actors", "run": True})


@pytest.mark.parametrize("error", ["Listener error\n  Refused: still referenced by /Game/B ", "UEFN listener is offline"])
def test_delete_asset_refusal_answer(both, error) -> None:
    from backend.tools.uefn import assets

    assets._said_no.clear()
    want = [assets._no_answer("/Game/A", error, now=100.0), assets._no_answer("/Game/A", error, now=101.0)]
    got = both[1].probe("no_answer", {"conv_id": f"parity-{len(error)}", "asset_path": "/Game/A", "error": error})
    assert got == want


def test_record_compile_writes_pythons_entry(both, monkeypatch) -> None:
    from backend.tools.verse import verse_stats

    kept: list[dict] = []
    monkeypatch.setattr(verse_stats, "_append", kept.append)
    codes = {"3512": 2, "3100": 1}
    files = [f"Content/Verse/f{i}.verse" for i in range(55)]
    verse_stats.record_compile(codes, files)
    want = {k: v for k, v in kept[0].items() if k != "ts"}
    got = {k: v for k, v in both[1].probe("compile_entry", {"codes": codes, "files": files}).items() if k != "ts"}
    assert got == want
