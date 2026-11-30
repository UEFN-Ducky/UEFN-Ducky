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


# --- verse_harness -------------------------------------------------------------------


def _files(root) -> dict[str, bytes]:
    return {str(p.relative_to(root)).replace("\\", "/"): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file()}


def _both_roots(tmp_path):
    py, rs = tmp_path / "py", tmp_path / "rs"
    py.mkdir()
    rs.mkdir()
    return py, rs


def test_the_scaffold_is_pythons(rust_store) -> None:
    from backend.testing.verse_harness import scaffold_content

    assert _probe(rust_store, {"fn": "scaffold_content"}) == scaffold_content()


@pytest.mark.parametrize("lines", [
    ["LogVerse: [DUCKY-TEST] PASS leveling.xp: got 100  \r", "[DUCKY-TEST] FAIL move.speed: expected 1 got 2",
     "[DUCKY-TEST] SKIP net.x:", "[DUCKY-TEST] PASS summary: 1 passed, 1 failed", "[DUCKY-TEST] Summary pending",
     "[DUCKY-TEST]PASS nospace: x", "noise", "[DUCKY-TEST] PASS a:b:c: d"],
    [],
])
def test_log_results_parse_as_python(rust_store, lines) -> None:
    from backend.testing.verse_harness import parse_test_results

    _same(_probe(rust_store, {"fn": "parse_test_results", "lines": lines}), parse_test_results(lines))


def _seed_tests(root) -> None:
    tests = root / "Verse" / "DuckyTests"
    tests.mkdir(parents=True)
    (tests / "b_cases.verse").write_bytes(b'ExpectEqual("b.one", X, 1)\r\nExpectTrue( "b.two", Y)\nExpectInRangeF("b.three", Z, 0.0, 1.0)\n')
    (tests / "A_empty.verse").write_text("# nothing here\n", encoding="utf-8")
    scen = root / ".ducky" / "tests"
    scen.mkdir(parents=True)
    (scen / "z.json").write_text(json.dumps({"device": "btn", "expect_effects": ["grant_item"]}), encoding="utf-8")
    (scen / "a.json").write_text(json.dumps({"name": "Alpha", "device": None, "event": "", "expect_effects": None}), encoding="utf-8")
    (scen / "broken.json").write_text("{nope", encoding="utf-8")


def test_harness_tests_are_listed_as_python(rust_store, tmp_path) -> None:
    from backend.testing.verse_harness import list_harness_tests

    _seed_tests(tmp_path)
    root = str(tmp_path)
    _same(_probe(rust_store, {"fn": "list_harness_tests", "root": root}), list_harness_tests(root))
    _same(_probe(rust_store, {"fn": "list_harness_tests", "root": str(tmp_path / "none")}), [])


@pytest.mark.parametrize("name", ["Button grants sword!", "  ", "été/../x"])
def test_scenarios_save_and_load_as_python(rust_store, tmp_path, name) -> None:
    from backend.testing.verse_harness import load_simulation_scenario, save_simulation_scenario

    py, rs = _both_roots(tmp_path)
    expected = save_simulation_scenario(str(py), name, "btn", "TriggeredEvent", ["grant_item", "hud"])
    _same(_probe(rust_store, {"fn": "save_simulation_scenario", "root": str(rs), "name": name, "device": "btn",
                              "event": "TriggeredEvent", "expect_effects": ["grant_item", "hud"]}), expected)
    assert _files(rs) == _files(py)
    stem = expected["path"].rsplit("/", 1)[-1][:-5]
    for ask in [stem, f"sim:{stem}", expected["path"], f"{stem}.json", "missing", ""]:
        _same(_probe(rust_store, {"fn": "load_simulation_scenario", "root": str(rs), "name_or_path": ask}),
              load_simulation_scenario(str(py), ask))


ADDS = [
    {"name": "math.sum", "kind": "equal", "actual": "1 + 1", "expected": "2"},
    {"name": "flag", "kind": "TRUE", "condition": "Ready?", "setup_line": "Ready := true   "},
    {"name": "speed", "kind": "in-range", "actual": "600.0", "lo": "1.0"},
    {"name": "leveling.xp_per_level", "kind": "equal"},
    {"name": 'say "hi"', "kind": "eq"},
    {"name": "bad", "kind": "loop"},
]


def test_verse_test_cases_are_added_as_python(rust_store, tmp_path) -> None:
    from backend.testing.verse_harness import add_verse_test_case

    py, rs = _both_roots(tmp_path)
    for case in ADDS:
        args = {k: v for k, v in case.items() if k not in ("name", "kind")}
        try:
            expected = add_verse_test_case(str(py), case["name"], case["kind"], **args)
        except ValueError as exc:
            expected = {"raised": str(exc)}
        _same(_probe(rust_store, {"fn": "add_verse_test_case", "root": str(rs), **case}), expected)
        assert _files(rs) == _files(py)


@pytest.mark.parametrize("text", [
    "x := class():\r\n    RunAllTests() : void =\r\n        Y := 1\r\n    OnBegin<override>()<suspends> : void =\r\n        RunAllTests()\r\n",
    "no marker here\n\n\n",
    "    OnBegin<override>() : void = {}\n",
])
def test_a_hand_written_harness_gets_the_case_as_python(rust_store, tmp_path, text) -> None:
    from backend.testing.verse_harness import HARNESS_REL, add_verse_test_case

    py, rs = _both_roots(tmp_path)
    for root in (py, rs):
        (root / HARNESS_REL).parent.mkdir(parents=True)
        (root / HARNESS_REL).write_bytes(text.encode("utf-8"))
    expected = add_verse_test_case(str(py), "n", "true", condition="Ok?")
    _same(_probe(rust_store, {"fn": "add_verse_test_case", "root": str(rs), "name": "n", "kind": "true", "condition": "Ok?"}), expected)
    assert _files(rs) == _files(py)


@pytest.mark.parametrize("sim,expect", [
    ({"ok": True, "effects": [{"kind": "hud"}, {"kind": "grant_item"}, {"kind": None}], "steps": 3}, ["grant_item", "", "score"]),
    ({"effects": [{"kind": "hud"}]}, ["hud"]),
    ({"ok": False, "effects": []}, []),
    ({}, ["x", 1]),
])
def test_simulation_effects_compare_as_python(rust_store, sim, expect) -> None:
    from backend.testing.verse_harness import compare_simulation_effects

    _same(_probe(rust_store, {"fn": "compare_simulation_effects", "sim_result": sim, "expect_effects": expect}),
          compare_simulation_effects(sim, expect))


# --- live_graph, session_play, suite --------------------------------------------------


@pytest.mark.parametrize("raw", [
    None, "", "not json", "  {\"nodes\": [1]}  ", "printed: {\"nodes\": [], \"source\": \"x\"} done", "[1, 2]", "} {",
    {"returnValue": "{\"nodes\": [{\"id\": \"a\"}], \"edges\": null}"},
    {"returnValue": {"result": {"nodes": [], "count": 9}}},
    {"result": {"nodes": [1]}, "source": "kept"}, {"result": [1], "nodes": [2], "source": ""},
    {"nodes": "many"}, {"count": 3, "nodes": [], "source": 0},
])
def test_snapshots_are_coerced_as_python(rust_store, raw) -> None:
    from backend.testing.live_graph import _coerce_snapshot

    _same(_probe(rust_store, {"fn": "coerce_snapshot", "raw": raw, "source": "listener"}), _coerce_snapshot(raw, source="listener"))


@pytest.mark.parametrize("raw", [
    {"playing": True, "player_count": 0, "hasPlayer": 1}, "{\"isPlaying\": 1, \"playerCount\": 0, \"numPlayers\": \"2\"}",
    {"sessionActive": "yes", "player_count": None, "playerCount": 3.7}, {"in_session": 0, "player_count": "x"},
    {"player_count": [1]}, "[]", "nope", 7, {"numPlayers": True},
])
def test_epic_session_status_reads_as_python(rust_store, raw) -> None:
    from backend.tools.tester.session_play import _as_dict, _from_epic_status

    _same(_probe(rust_store, {"fn": "from_epic_status", "raw": raw}), _from_epic_status(_as_dict(raw)))


def _suite(monkeypatch, root, name: str, args: dict[str, Any]) -> Any:
    from backend.tools.support import plugin_gate
    from backend.tools.tester import suite

    monkeypatch.setattr(suite, "_project_root", lambda: str(root))
    monkeypatch.setattr(plugin_gate, "require_plugin", lambda _pid: None)  # the app's uefn plugin is on
    return json.loads(getattr(suite, name)(**args))


def _rust_tool(rust: Any, root, name: str, args: dict[str, Any]) -> Any:
    from .test_tools_core import first_text, rust_call

    reply = rust_call(rust, root, name, args)
    assert reply.get("isError") is False, reply
    return json.loads(first_text(reply))


@pytest.mark.parametrize("name,args", [
    ("simulate_device_event", {"device": "btn", "snapshot_json": json.dumps(CHAIN)}),
    ("simulate_device_event", {"device": "trig", "event": "", "snapshot_json": json.dumps(CHAIN), "pretty": True}),
    ("device_graph_audit", {"snapshot_json": json.dumps(CHAIN)}),
    ("device_graph_audit", {"snapshot_json": json.dumps(LOOSE), "pretty": True}),
    ("tester_run_simulation", {"device": "btn", "expect_effects": ["grant_item", "teleport"], "snapshot_json": json.dumps(CHAIN)}),
    ("tester_run_simulation", {"device": "Granter", "event": "", "snapshot_json": json.dumps(CHAIN)}),
    ("tester_run_simulation", {"snapshot_json": json.dumps(CHAIN)}),
    ("tester_run_simulation", {"name": "missing", "snapshot_json": json.dumps(CHAIN)}),
    ("tester_create_simulation", {"name": " ", "device": "btn"}),
])
def test_offline_tester_tools_answer_as_python(rust_store, monkeypatch, tmp_path, name, args) -> None:
    py, rs = _both_roots(tmp_path)
    _same(_rust_tool(rust_store, rs, name, args), _suite(monkeypatch, py, name, args))


def test_saved_simulations_and_cases_round_trip_as_python(rust_store, monkeypatch, tmp_path) -> None:
    py, rs = _both_roots(tmp_path)
    steps = [
        ("tester_create_simulation", {"name": "Grant check", "device": " btn ", "expect_effects": ["grant_item"]}),
        ("tester_create_simulation", {"name": "Hud", "device": "grant", "event": "", "expect_effects": None}),
        ("tester_list_tests", {}),
        ("tester_run_simulation", {"name": "Grant_check", "snapshot_json": json.dumps(CHAIN)}),
        ("tester_run_simulation", {"name": "sim:Hud", "device": "btn", "expect_effects": ["hud"], "snapshot_json": json.dumps(CHAIN)}),
        ("verse_test_add_case", {"name": "math.sum", "actual": "1 + 1", "expected": "2"}),
        ("verse_test_add_case", {"name": "flag", "kind": "true", "condition": "Ready?", "setup_line": "Ready := true"}),
        ("verse_test_add_case", {"name": "bad", "kind": "loop"}),
        ("verse_test_add_case", {"name": "  "}),
        ("tester_list_tests", {"pretty": True}),
    ]
    for name, args in steps:
        _same(_rust_tool(rust_store, rs, name, args), _suite(monkeypatch, py, name, args))
        assert _files(rs) == _files(py), name
