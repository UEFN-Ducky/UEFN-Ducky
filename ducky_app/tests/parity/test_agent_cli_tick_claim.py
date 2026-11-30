"""Plan ticks a turn that changed nothing claimed are undone: Rust (`agent/cli/tick_claim.rs`)
reads the ticks, the invented files, the journal rows and the reply line as
`coding_agents/tick_claim_guard.py` does, and reopens the same steps with the same notes.
"""

from __future__ import annotations

import json
import shutil
import uuid
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

REPLY = """The map is built.

## Inventory
- **Verse device** / `game_manager.verse`, `pet_manager.verse`, `hud.verse` — compiled, 0 errors.
- Wrote `Verse/Kept/kept.verse` and `Content/Verse/real.verse`.
"""

RECORDS = [
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "completed"}, "status": "success"},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": " b ", "status": "Done"}, "status": "success"},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "in_progress"}, "status": "success"},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": ""}, "status": "success"},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "completed"}, "status": "error"},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "completed"}, "status": "success",
     "result": json.dumps({"ok": False, "error": "refused"})},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "completed"}, "status": "success",
     "result": {"ok": False}},
    {"name": "ducky_plan_update_node", "arguments": {"node_id": "a", "status": "completed"}, "status": "success", "result": "not json"},
    {"name": "ducky_call_tool", "arguments": {"name": "ducky_plan_update_node", "arguments": {"node_id": "c", "status": "completed"}},
     "status": "success"},
    {"name": "ducky_update_plan", "status": "success", "arguments": {
        "nodes": [{"id": "x", "status": "completed", "children": [{"id": "y", "status": "completed"}, {"id": "x", "status": "completed"}]},
                  {"id": "z", "status": "pending"}, "junk"],
        "todos": json.dumps([{"id": "t", "status": "completed"}])}},
    {"name": "ducky_update_plan", "status": "success", "arguments": {"nodes": "not json"}},
    {"name": "workspace_write_file", "arguments": {"node_id": "a", "status": "completed"}, "status": "success"},
    {"name": "ducky_plan_update_node", "arguments": "not a dict", "status": "success"},
]
ENTRIES = [
    [],
    [{"op": "write", "outcome": "ok"}],
    [{"op": "write"}],
    [{"op": "write", "outcome": "blocked"}],
    [{"op": "write", "outcome": None}],
    [{"op": "editor", "editor": {"program": "ducky"}}],
    [{"op": "editor", "editor": {"program": "ducky"}}, {"op": "editor", "editor": {"program": "blender"}}],
    [{"op": "editor", "editor": None}],
]
LINES = [
    (["1"], ["a.verse"]),
    (["1", "2"], ["a.verse", "b.verse"]),
    ([str(n) for n in range(1, 11)], [f"f{n}.verse" for n in range(9)]),
]
NODES = [
    {"id": "verse", "content": "Write the game manager", "body_markdown": "Done when it compiles."},
    {"id": "pets", "content": "Write the pet manager"},
    {"id": "old", "content": "Pick the art style"},
    {"id": "sec", "content": "HUD", "kind": "subplan", "children": [
        {"id": "ui", "content": "Build the HUD", "body_markdown": "x\n\n" + "Reopened by Ducky: the reply that ticked this listed files that are not in the project, and that turn changed nothing."},
        {"id": "ui2", "content": "Wire the HUD"},
    ]},
]
TICKED = ["verse", "pets", "", "verse", "ui", "gone", "ui2"]
DONE = ["verse", "pets", "old", "ui"]


def _island(tmp_path) -> str:
    root = tmp_path / "Island"
    (root / "Content" / "Verse").mkdir(parents=True)
    (root / "Content" / "Verse" / "real.verse").write_text("x", encoding="utf-8")
    (root / "Content" / "Deep" / "Kept").mkdir(parents=True)
    (root / "Content" / "Deep" / "Kept" / "KEPT.verse").write_text("x", encoding="utf-8")
    (root / "Saved").mkdir()
    (root / "Saved" / "hud.verse").write_text("x", encoding="utf-8")
    return str(root)


def _rec(raw: dict[str, Any]) -> SimpleNamespace:
    return SimpleNamespace(name=raw["name"], arguments=raw["arguments"], status=raw["status"], result=raw.get("result"))


def _journal(monkeypatch: pytest.MonkeyPatch, entries: Any) -> None:
    def get_run(run_id, *, project_root):
        if isinstance(entries, BaseException):
            raise entries
        return {"entries": entries}

    monkeypatch.setattr("backend.workspace.runtime.get_writer", lambda: SimpleNamespace(journal=SimpleNamespace(get_run=get_run)))


def test_pure_parts_match_python(rust, tmp_path, monkeypatch: pytest.MonkeyPatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import tick_claim_guard as guard

    root = _island(tmp_path)
    written = ["pet_manager.verse"]  # the reply's own path: a written file is never invented
    changed = []
    for entries in ENTRIES:
        _journal(monkeypatch, entries)
        changed.append(guard.run_changed_project("run-1", root))
    expected = {
        "ticked": [guard.ticked_steps(_rec(r)) for r in RECORDS],
        "invented": guard.invented_files(REPLY, written, root),
        "changed": changed,
    }
    status, body = rust.request("/__rs/cli/tick_claim", {
        "records": RECORDS, "invented": {"text": REPLY, "written": written, "root": root}, "entries": ENTRIES,
        "lines": [list(pair) for pair in LINES]})
    assert status == 200 and body["ok"], body
    assert {k: body[k] for k in expected} == expected
    assert "game_manager.verse" in expected["invented"] and "pet_manager.verse" not in expected["invented"]
    for (reopened, missing), line in zip(LINES, body["lines"]):
        shown = ", ".join(reopened[:8]) + (f" and {len(reopened) - 8} more" if len(reopened) > 8 else "")
        files = ", ".join(missing[:8]) + (f" and {len(missing) - 8} more" if len(missing) > 8 else "")
        plural = "s" if len(reopened) != 1 else ""
        assert line == (f"{len(reopened)} plan step{plural} ticked this turn {'were' if plural else 'was'} reopened ({shown}): "
                        f"the reply lists {files}, which {'are' if len(missing) != 1 else 'is'} not in the project, and this turn "
                        "changed nothing. Do the work, then tick.")


def test_undo_reopens_the_same_steps(rust, tmp_path, monkeypatch: pytest.MonkeyPatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import plans, tick_claim_guard as guard, tick_gate

    root = _island(tmp_path)
    monkeypatch.setenv("DUCKY_STORE_BACKEND_PLANS", "files")
    monkeypatch.setattr(tick_gate, "check_tick", lambda cid, node: None)
    monkeypatch.setattr(plans, "_push_assignment_invalidated", lambda *args: None)
    monkeypatch.setattr(plans, "push_plan_updated", lambda plan: None)
    _journal(monkeypatch, ValueError("no run"))
    chat = f"lead-{uuid.uuid4().hex[:8]}"
    try:
        plans.create_plan(chat, nodes=NODES, project_root=root)
        for nid in DONE:
            plans.update_node(chat, nid, status="completed", project_root=root)
        line = guard.undo_unearned_ticks(chat, "run-1", TICKED, REPLY, [], root)
        steps = {n["id"]: {"status": n["status"], "body_markdown": n.get("body_markdown", "")}
                 for n in plans._flatten_nodes(plans.load_plan(chat, root)["nodes"]) if n["id"] in DONE}
    finally:
        plans.drain_after_save()

    # Python kept this plan in files (above); Rust is handed the nodes and keeps plans in
    # ducky.db, which refuses a project whose old plan files were never folded in.
    shutil.rmtree(Path(root) / ".ducky", ignore_errors=True)
    done = [{**n, "status": "completed"} if n["id"] in DONE else n for n in NODES]
    done[3] = {**done[3], "children": [{**c, "status": "completed"} if c["id"] in DONE else c for c in NODES[3]["children"]]}
    status, body = rust.request("/__rs/cli/tick_claim", {"undo": {
        "chat_id": chat, "nodes": done, "ticked": TICKED, "text": REPLY, "written": [], "root": root}})
    assert status == 200 and body["ok"], body
    got = body["undo"]
    assert sorted(got["completed_before"]) == sorted(DONE)
    assert got["line"] == line and line and line.startswith("3 plan steps")
    assert {nid: got["steps"][nid] for nid in DONE} == steps
