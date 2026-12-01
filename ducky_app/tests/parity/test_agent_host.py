"""G4 gap ports (``crates/backend/src/agent_host``): the event batcher, the Workflows editor's
settings, the folders a workflow run lends and the play-test nodes answer as Python does."""

from __future__ import annotations

import os
from pathlib import Path

import pytest


def _text(conv: str, text: str, run: str = "r1") -> dict:
    return {"type": "text_delta", "conv_id": conv, "run_id": run, "text": text}


# Each op: what the host loop does at time t (seconds).
_OPS = [
    {"op": "feed", "t": 0.0, "event": _text("a", "Hel")},
    {"op": "feed", "t": 0.02, "event": _text("a", "lo")},
    {"op": "feed", "t": 0.03, "event": {"type": "thinking", "conv_id": "a", "run_id": "r1", "text": "hm"}},
    {"op": "flush_due", "t": 0.05},
    {"op": "flush_due", "t": 0.1},
    {"op": "feed", "t": 0.11, "event": {"type": "status", "conv_id": "a", "run_id": "r1", "text": "one"}},
    {"op": "feed", "t": 0.12, "event": {"type": "status", "conv_id": "a", "run_id": "r1", "text": "two", "waiting": True}},
    {"op": "feed", "t": 0.13, "event": {"type": "tool", "conv_id": "a", "run_id": "r1", "tool": {"name": "spawn_actor"}}},
    {"op": "feed", "t": 0.14, "event": _text("b", "other chat", run="r9")},
    {"op": "set_visible", "t": 0.15, "ids": ["b"]},
    {"op": "feed", "t": 0.2, "event": _text("a", "hidden")},
    {"op": "flush_due", "t": 0.6},
    {"op": "flush_due", "t": 1.3},
    {"op": "feed", "t": 1.4, "event": {"type": "tool_done", "conv_id": "a", "run_id": "r1"}},
    {"op": "feed", "t": 1.5, "event": {"type": "status", "conv_id": "a", "run_id": "r1", "text": "Compacting · 40s", "waiting": True}},
    {"op": "flush_due", "t": 2.6},
    {"op": "feed", "t": 2.7, "event": {"type": "link", "conv_id": "c"}},
    {"op": "feed", "t": 2.8, "event": {"type": "error", "conv_id": "a", "run_id": "r1", "text": "boom"}},
    {"op": "flush_due", "t": 4.0},
    {"op": "set_visible", "t": 4.1, "ids": None},
    {"op": "feed", "t": 4.2, "event": {"type": "tool", "conv_id": "d", "run_id": "r2", "tool": "not a dict"}},
    {"op": "feed", "t": 4.25, "event": _text("d", "x", run="r2")},
    {"op": "flush_due", "t": 130.0},
    {"op": "feed", "t": 131.0, "event": _text("e", "end me", run="r3")},
    {"op": "feed", "t": 131.01, "event": {"type": "agent_stopped", "conv_id": "e", "run_id": "r3"}},
    {"op": "flush", "t": 132.0},
    {"op": "flush_due", "t": 2000.0},
]


def _python_batching(ops: list[dict]) -> dict:
    from frontend.agent_host.batching import Batcher

    clock = [0.0]
    emits: list = []
    batcher = Batcher(lambda conv, events: emits.append([conv, events]), clock=lambda: clock[0])
    pending = []
    for op in ops:
        clock[0] = op["t"]
        if op["op"] == "feed":
            batcher.feed(op["event"])
        elif op["op"] == "flush_due":
            batcher.flush_due()
        elif op["op"] == "flush":
            batcher.flush()
        else:
            batcher.set_visible(op["ids"])
        pending.append(batcher.has_pending())
    return {"emits": emits, "pending": pending}


def test_batcher_emits_the_same_batches(rust_store) -> None:
    status, ours = rust_store.request("/__rs/agent_host/batching", {"ops": _OPS})
    assert status == 200, ours
    assert ours == _python_batching(_OPS)


def test_coalesce_matches(rust_store) -> None:
    from frontend.agent_host.batching import coalesce

    events = [_text("a", "x"), _text("a", "y"), _text("a", "z", run="r2"), {"type": "status", "conv_id": "a", "run_id": "r2", "text": "1"},
              {"type": "status", "conv_id": "a", "run_id": "r2", "text": "2"}, {"type": "thinking", "conv_id": "a", "run_id": "r2", "text": None},
              {"type": "thinking", "conv_id": "a", "run_id": "r2", "text": 5}]
    ops = [{"op": "feed", "t": 0.0, "event": e} for e in events] + [{"op": "flush", "t": 0.01}]
    status, ours = rust_store.request("/__rs/agent_host/batching", {"ops": ops})
    assert status == 200, ours
    assert ours["emits"] == [["a", coalesce(events)]]


def _method(rust_store, name: str, args: dict) -> dict:
    status, ours = rust_store.request(f"/__rs/agent_host/method/{name}", args)
    assert status == 200, ours
    return ours


def test_editor_prefs_share_one_file(rust_store) -> None:
    from backend.automations import editor_prefs

    assert _method(rust_store, "workflow_editor_prefs", {}) == {"answer": {"ok": True, "prefs": editor_prefs.load()}}
    saved = _method(rust_store, "set_workflow_editor_prefs", {"prefs": {"grid": "dots", "snap": False, "junk": 1}})
    assert saved == {"answer": {"ok": True, "prefs": {"grid": "dots", "snap": False}}}
    assert editor_prefs.load() == {"grid": "dots", "snap": False}
    editor_prefs.save({"panelZoom": {"list": 1.2}, "tool": "pan"})
    got = _method(rust_store, "workflow_editor_prefs", {})["answer"]
    assert got == {"ok": True, "prefs": editor_prefs.load()}
    big = {"collapsed": "x" * 16_000}
    try:
        editor_prefs.save(big)
        python = {"ok": True}
    except ValueError as exc:
        python = {"ok": False, "error": str(exc)}
    assert _method(rust_store, "set_workflow_editor_prefs", {"prefs": big}) == {"answer": python}
    assert _method(rust_store, "set_workflow_editor_prefs", {"prefs": None}) == {"answer": {"ok": True, "prefs": editor_prefs.load()}}


def _folder_inputs() -> list:
    home = Path.home()
    out = ["", None, 5, "rel/path", "a\nb", str(home), str(home.parent), home.anchor, str(home / ".ssh" / "keys"),
           str(home / "ducky-parity-g4" / "out"), f'  "{home / "ducky-parity-g4"}"  ', "~/ducky-parity-g4/x",
           str(home / "ducky-parity-g4" / "a" / ".." / "b"), __file__, os.environ.get("LOCALAPPDATA", "") + "/x"]
    if os.name == "nt":
        out += ["%USERPROFILE%\\ducky-parity-g4", "${USERPROFILE}\\ducky-parity-g4\\y", "%NOPE_G4%\\x",
                os.environ.get("WINDIR", "C:\\Windows") + "\\System32"]
    else:
        out += ["$HOME/ducky-parity-g4", "${HOME}/ducky-parity-g4/y", "/etc/../srv/x"]
    return out


def test_usable_and_named_folders_match(rust_store) -> None:
    from backend.workspace import run_folders

    inputs = _folder_inputs()
    status, ours = rust_store.request("/__rs/agent_host/run_folders/usable", {"inputs": inputs})
    assert status == 200, ours
    assert ours["folders"] == [run_folders.usable_folder(raw) for raw in inputs]
    nodes = [{"type": "input.text", "config": {"value": v}} for v in inputs] + [{"type": "input.number", "config": {"value": str(Path.home() / "n")}}]
    status, ours = rust_store.request("/__rs/agent_host/run_folders/named", {"nodes": nodes})
    assert status == 200, ours
    assert ours["folders"] == run_folders.named_folders(nodes)


def test_grants_cross_backends(rust_store) -> None:
    from backend.workspace import run_folders

    lent = str(Path.home() / "ducky-parity-g4" / "lent")
    release = run_folders.grant("g4-py", [lent, ""], 60)
    status, ours = rust_store.request("/__rs/agent_host/run_folders/granted", {"conv_id": "g4-py", "roots": [lent, lent + "x"]})
    assert status == 200, ours
    assert ours["folders"] == run_folders.granted("g4-py")
    assert ours["roots"] == [run_folders.is_granted_root(lent, "g4-py"), run_folders.is_granted_root(lent + "x", "g4-py")] == [True, False]
    release()
    _, ours = rust_store.request("/__rs/agent_host/run_folders/granted", {"conv_id": "g4-py"})
    assert ours["folders"] == run_folders.granted("g4-py") == []

    _, made = rust_store.request("/__rs/agent_host/run_folders/grant", {"conv_id": "g4-rs", "folders": [lent], "seconds": 60})
    assert made["key"]
    assert run_folders.granted("g4-rs") == [lent]
    assert run_folders.granted("g4-other") == []
    rust_store.request("/__rs/agent_host/run_folders/release", {"key": made["key"]})
    assert run_folders.granted("g4-rs") == []
    _, none = rust_store.request("/__rs/agent_host/run_folders/grant", {"conv_id": "", "folders": [lent]})
    assert none == {"key": None}


def _offline() -> bool:
    from backend.testing.live_graph import tester_uefn_status
    from frontend.window_view import _uefn_running

    return not _uefn_running() and not tester_uefn_status().get("uefn_online")


def test_play_nodes_offline_match(rust_store) -> None:
    from backend.automations import play

    if not _offline():
        pytest.skip("UEFN is open on this PC: the play nodes would act on the person's session")
    def step(ntype: str, config: dict | None = None) -> dict:
        return _method(rust_store, "workflow_uefn_step", {"type": ntype, "config": config or {}, "payload": {}})
    assert step("uefn.check") == {"answer": play.check_uefn({})}
    assert step("uefn.check", {"project": str(Path.home() / "Nope")}) == {"answer": play.check_uefn({"project": str(Path.home() / "Nope")})}
    assert step("uefn.game.start", {"wait_player": 5}) == {"answer": play.start_game({"wait_player": 5})}
    assert step("uefn.game.stop") == {"answer": play.stop_game({})}
    assert "doesn't answer this yet" in step("uefn.launch")["error"]
