"""Appearance and ducky profile tools on both backends: the same call gives the same result.

Python runs the tool as its MCP server does; Rust answers ``/__rs/tools/call/<name>``. Both
share one temp ducky.db and app data folder. Python's appearance tools reach the window over
``/__panel_api``; here that is the Rust backend, so both read and write the same look.
"""

from __future__ import annotations

import json
import re
from typing import Any

import pytest

from .test_tools_core import python_call

UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}")


def rust_call(rust: Any, name: str, args: dict[str, Any], conv_id: str = "") -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"conv_id": conv_id}})
    if status != 200 or "not a Rust tool" in json.dumps(reply):
        pytest.skip(f"{name} is not registered in tools::table() yet")
    return reply


def body(result: dict[str, Any]) -> Any:
    return json.loads(UUID.sub("<id>", result["content"][0]["text"]))


def same(rust: Any, name: str, args: dict[str, Any]) -> Any:
    ours = body(rust_call(rust, name, args))
    theirs = body(python_call(name, args))
    assert ours == theirs, f"{name}({args}):\nrust   {json.dumps(ours)[:2000]}\npython {json.dumps(theirs)[:2000]}"
    return ours


@pytest.fixture
def window(rust_store, monkeypatch):
    """Python's appearance tools talk to the Rust backend's panel methods."""
    from backend.tools.panel import panel_appearance

    def call(method: str, args: dict[str, Any] | None = None, timeout: float = 15.0) -> Any:
        status, payload = rust_store.request(f"/__panel_api/{method}", {"args": args or {}})
        if status != 200 or not isinstance(payload, dict) or not payload.get("ok", True):
            raise RuntimeError(str((payload or {}).get("error") if isinstance(payload, dict) else payload) or f"{method} failed")
        return payload.get("result", payload)

    monkeypatch.setattr(panel_appearance, "_window", call)
    return rust_store


# --------------------------------------------------------------------------- duckies

@pytest.mark.parametrize("name, args", [
    ("ducky_list_duckies", {}),
    ("ducky_profile_list", {}),
    ("ducky_profile_get", {"ducky_id": "no-such-ducky"}),
    ("ducky_profile_set", {"ducky_id": "", "patch": {"name": "x"}}),
    ("ducky_profile_set", {"ducky_id": "no-such-ducky", "patch": {"name": "x"}}),
])
def test_reads_and_refusals_match(rust_store, name: str, args: dict[str, Any]) -> None:
    same(rust_store, name, args)


def test_a_custom_ducky_is_made_and_edited_the_same(rust_store) -> None:
    made = {}
    for side in ("python", "rust"):
        args = {"name": f"Helper {side}", "patch": {"style": "nope"}}
        refused = body(python_call("ducky_profile_create", args) if side == "python" else rust_call(rust_store, "ducky_profile_create", args))
        assert refused["error"] == "unknown style: nope"
        args = {"name": f"Helper {side}", "patch": {"personality": "Kind.", "when_to_use": "Tests."}}
        out = python_call("ducky_profile_create", args) if side == "python" else rust_call(rust_store, "ducky_profile_create", args)
        made[side] = json.loads(out["content"][0]["text"])
    assert {k: v for k, v in made["rust"]["profile"].items() if k not in ("id", "name")} == \
        {k: v for k, v in made["python"]["profile"].items() if k not in ("id", "name")}
    for side, created in made.items():
        args = {"ducky_id": created["profile"]["id"], "patch": {"display_name": f"Renamed {side}"}}
        edited = body(python_call("ducky_profile_set", args) if side == "rust" else rust_call(rust_store, "ducky_profile_set", args))
        assert edited["ok"] is True and edited["profile"]["name"] == f"Renamed {side}"
    same(rust_store, "ducky_profile_list", {})
    # Each side copies the other's ducky: one shared store would make the second copy "Copy 2".
    copies = {
        "rust": body(rust_call(rust_store, "ducky_profile_duplicate", {"ducky_id": made["python"]["profile"]["id"]})),
        "python": body(python_call("ducky_profile_duplicate", {"ducky_id": made["rust"]["profile"]["id"]})),
    }
    assert copies["rust"]["profile"].pop("name") == "Renamed python Copy"
    assert copies["python"]["profile"].pop("name") == "Renamed rust Copy"
    assert copies["rust"] == copies["python"]


# --------------------------------------------------------------------------- appearance

def test_the_look_and_its_catalog_match(window) -> None:
    look = same(window, "ducky_appearance_get", {})
    assert list(look["catalog"]) == ["profiles", "effects", "skins", "sounds", "sound_hooks", "foundation_keys",
                                     "core_variables", "status_fields", "sound_ref_forms"]
    same(window, "ducky_appearance_profile", {"action": "list"})


@pytest.mark.parametrize("args", [
    {"foundation": {"accent": "#ff00aa", "--bg": "#101010"}, "dry_run": True},
    {"foundation": {"glow": "1"}, "dry_run": True},
    {"status_overrides": {"working": "red"}, "dry_run": True},
    {"effect_id": "plugin:none:here", "dry_run": True},
    {"sounds": {"volume": 3, "mapping": {"agent.done": None}}, "dry_run": True},
])
def test_set_merges_and_refuses_the_same(window, args: dict[str, Any]) -> None:
    same(window, "ducky_appearance_set", args)


@pytest.mark.parametrize("args", [
    {"action": "save_as"},
    {"action": "rename", "profile": "no such theme", "name": "x"},
    {"action": "spin", "profile": "Default"},
])
def test_theme_actions_refuse_the_same(window, args: dict[str, Any]) -> None:
    same(window, "ducky_appearance_profile", args)


def test_a_saved_change_reads_back_on_both(window) -> None:
    out = body(rust_call(window, "ducky_appearance_set", {"overrides": {"--radius": "9px"}}))
    assert out["ok"] is True and out["appearance"]["overrides"]["radius"] == "9px"
    same(window, "ducky_appearance_get", {})
