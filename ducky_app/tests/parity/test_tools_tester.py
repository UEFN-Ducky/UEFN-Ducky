"""The tester's offline helpers (``backend/testing/``) on both backends: Python's real
functions against Rust's probe (``/__rs/tools/tester/probe``) on made-up snapshots and
Verse files."""

from __future__ import annotations

import json
from typing import Any

import pytest


def _probe(rust: Any, body: dict[str, Any]) -> Any:
    status, reply = rust.request("/__rs/tools/tester/probe", body)
    assert status == 200, reply
    return reply


def _same(got: Any, expected: Any) -> None:
    assert json.dumps(got) == json.dumps(expected)


CHAIN = {
    "nodes": [
        {"id": "btn", "label": "Start Button", "class": "BP_Creative_Button_C", "kind": "device"},
        {"id": "trig", "path": "Level.Trigger_2", "class": "Trigger_Device"},
        {"id": "grant", "label": "Granter", "class": "Item_Granter_Device"},
        {"id": "hud", "class": "HUD_Message_Device"},
        {"id": "mgr", "class": "game_manager", "kind": "verse_script"},
        {"id": "pad", "label": "Spawn A", "class": "Player_Spawner_Device"},
        {"id": "lonely", "class": "Timer_Device"},
        {"id": 7, "class": "Teleporter_Device"},
    ],
    "edges": [
        {"from": "btn", "to": "level.trigger_2", "wired": True, "field": "OnPress"},
        {"from": "trig", "to": "grant", "wired": True},
        {"from": "trig", "to": "mgr", "wired": 1},
        {"from": "mgr", "to": "hud", "wired": True},
        {"from": "mgr", "to": "btn", "wired": True},
        {"from": "grant", "to": "ghost", "wired": True, "kind": "event"},
        {"from": "hud", "field": "Next", "wired": False, "verse_type": "trigger_device"},
        {"from": "pad", "to": "7", "wired": True},
        {"from": None, "to": "pad", "wired": True},
    ],
}
LOOSE = {"nodes": [{"id": "v", "class": "my_device", "kind": "verse_source"}, {"id": "x", "class": "island_settings"}]}


@pytest.mark.parametrize("cls,kind", [
    ("BP_Creative_Button_C", ""), ("trigger", ""), ("", ""), ("Some_Device", "verse_source"), ("VerseDevice_C", ""),
    ("Timer_Device_C", ""), ("zzz", ""), ("CreativeTrigger", "device"), ("volume_device", ""),
])
def test_device_semantics_resolve_as_python(rust_store, cls, kind) -> None:
    from backend.testing.device_sim import resolve_semantics

    _same(_probe(rust_store, {"fn": "resolve_semantics", "cls": cls, "kind": kind}), list(resolve_semantics(cls, kind)))


@pytest.mark.parametrize("snapshot,device,event,depth", [
    (CHAIN, "btn", "InteractedWithEvent", 12),
    (CHAIN, "Start Button", "PressedEvent", 12),
    (CHAIN, "level.trigger_2", "TriggeredEvent", 1),
    (CHAIN, "GRANTER", "  ", 12),
    (CHAIN, "mgr", "Custom", 3),
    (CHAIN, "7", "TeleportedEvent", 12),
    (CHAIN, "pad", "SpawnedEvent", 0),
    (CHAIN, "btn", "InteractedWithEvent", -1),
    (CHAIN, "nope", "InteractedWithEvent", 12),
    (LOOSE, "v", "", 12),
    (LOOSE, "x", "TriggeredEvent", 12),
])
def test_the_device_simulation_is_pythons(rust_store, snapshot, device, event, depth) -> None:
    from backend.testing.device_sim import simulate_device_event

    got = _probe(rust_store, {"fn": "simulate_device_event", "snapshot": snapshot, "device": device, "event": event, "max_depth": depth})
    _same(got, simulate_device_event(snapshot, device, event, depth))


@pytest.mark.parametrize("snapshot", [
    CHAIN, LOOSE, {}, {"nodes": [{"id": "a"}, {"id": "b"}, {"id": "c"}],
                       "edges": [{"from": "a", "to": "b", "wired": True}, {"from": "b", "to": "c", "wired": True},
                                 {"from": "c", "to": "a", "wired": True}, {"from": "b", "to": "a", "wired": True}]},
])
def test_the_graph_audit_is_pythons(rust_store, snapshot) -> None:
    from backend.testing.device_sim import device_graph_audit

    _same(_probe(rust_store, {"fn": "device_graph_audit", "snapshot": snapshot}), device_graph_audit(snapshot))


def test_the_verse_device_scan_is_pythons(rust_store, tmp_path) -> None:
    from backend.testing.device_sim import scan_verse_devices_from_files

    files = {
        "Verse/game.verse": (
            "using { /Fortnite.com/Devices }\r\n"
            "game_manager := class(creative_device):\r\n"
            "    @editable\r\n    StartButton : button_device = button_device{}\r\n"
            "    @editable Doors : []door_device = array{}\r\n"
            "    @editable\n    Count : int, \n"
            "helper<public> := class<concrete>(creative_device):\n"
            "    @editable\n    Pad : player_spawner_device = player_spawner_device{}\n"
            "not_a_device := class():\n    X : int = 0\n"
        ),
        "Verse/Sub/round.verse": "round_device := class (  creative_device ) :\n    @editable  \n    Timer : timer_device = timer_device{}\n",
        "Verse/Sub/Game.digest.verse": "digested := class(creative_device):\n",
        "Verse/Sub/dupe.VERSE": "game_manager := class(creative_device):\n    @editable\n    Other : int = 1\n",
        "Content/extra.verse": "extra_device := class(creative_device):\n",
        "notes.txt": "x := class(creative_device):\n",
    }
    for rel, text in files.items():
        path = tmp_path / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text.encode("utf-8") + b"\xff")
    root = str(tmp_path)
    _same(_probe(rust_store, {"fn": "scan_verse_devices_from_files", "root": root}), scan_verse_devices_from_files(root))
    missing = str(tmp_path / "missing")
    _same(_probe(rust_store, {"fn": "scan_verse_devices_from_files", "root": missing}), scan_verse_devices_from_files(missing))
