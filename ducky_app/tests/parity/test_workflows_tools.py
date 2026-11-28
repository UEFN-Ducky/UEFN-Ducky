"""The workflow agent tools on both backends, on one temp ducky.db: the same call gives the
same answer, and what one saves the other reads back. Tests taking ``account`` run signed
out and signed in. No run here starts a real step: runs use value nodes only."""

from __future__ import annotations

import json
from typing import Any

import pytest

from .test_tools_core import python_call

_CODE = "export default async function run(inputs) {\n  return { text: 'hi' };\n}\n"
_GRAPH = {
    "nodes": [
        {"id": "s", "type": "start.manual", "x": 0, "y": 0, "label": "Go", "locked": True},
        {"id": "t", "type": "input.text", "x": 300, "y": 0, "config": {"value": "héllo"}},
        {"id": "c", "type": "code.js", "x": 600, "y": 0, "label": "Mine", "config": {"code": _CODE}},
    ],
    "edges": [{"source": "s", "target": "c"}],
    "groups": [{"id": "g", "name": "Box", "node_ids": ["t"]}, {"id": "h", "name": "Inner", "node_ids": ["c"], "parent_id": "g"}],
}


def _rust(rust: Any, name: str, args: dict[str, Any], identity: dict[str, Any] | None = None) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/workflows/tool/{name}", {"args": args, "identity": identity or {}})
    assert status == 200, reply
    return reply


def _python(name: str, args: dict[str, Any]) -> dict[str, Any]:
    import backend.tools.panel.panel_automations  # noqa: F401 - registers the workflow tools

    return python_call(name, args)


def _body(result: dict[str, Any]) -> Any:
    return json.loads(result["content"][0]["text"])


def _same(rust: Any, name: str, args: dict[str, Any]) -> Any:
    ours, theirs = _rust(rust, name, args), _python(name, args)
    assert ours.get("isError") == theirs.get("isError"), (name, args, ours, theirs)
    assert _body(ours) == _body(theirs), f"{name}{args}: rust {_body(ours)} != python {_body(theirs)}"
    return _body(ours)


def _saved(rust: Any, wid: str = "wf-t") -> dict[str, Any]:
    out = _body(_rust(rust, "save_workflow", {"workflow_id": wid, "name": "Tools", "description": "Make a picture", "graph": _GRAPH, "folder": "Tests"}))
    assert out["ok"] is True, out
    return out["workflow"]


def test_reads_are_alike(rust_store, account):
    rust = rust_store
    saved = _saved(rust)
    code = next(n for n in saved["graph"]["nodes"] if n["id"] == "c")["config"]
    assert "code" not in code and code["code_lines"] == 3  # an agent's read leaves the code out
    _same(rust, "get_workflow", {"workflow_id": "wf-t"})
    full = _same(rust, "get_workflow", {"workflow_id": "wf-t", "include_code": True})
    assert next(n for n in full["workflow"]["graph"]["nodes"] if n["id"] == "c")["config"]["code"] == _CODE
    _same(rust, "get_workflow", {"workflow_id": "nope"})
    _same(rust, "list_workflows", {})
    _same(rust, "list_workflow_versions", {"workflow_id": "wf-t"})
    _same(rust, "get_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c"})
    _same(rust, "get_workflow_node_code", {"workflow_id": "wf-t", "node_id": "nope"})


@pytest.mark.parametrize("args", [{}, {"plugin": "nope"}, {"fields": "inputs,outputs"}, {"fields": "all"}])
def test_the_catalog_is_alike(rust_store, args):
    _same(rust_store, "list_workflow_nodes", args)


@pytest.mark.parametrize("task", ["make a picture", "picture to 3D mesh", "the a", "play test my island", "zzz"])
def test_finding_is_alike(rust_store, account, task):
    _saved(rust_store)
    _same(rust_store, "find_workflows", {"task": task, "limit": 3})


def test_a_save_by_one_reads_back_in_the_other(rust_store, account):
    rust = rust_store
    _saved(rust)
    # Python saves the graph back without code: the code stays (its code_sha matches).
    read = _body(_python("get_workflow", {"workflow_id": "wf-t"}))["workflow"]
    assert _body(_python("save_workflow", {"workflow_id": "wf-t", "graph": read["graph"], "name": "Again"}))["ok"] is True
    full = _same(rust, "get_workflow", {"workflow_id": "wf-t", "include_code": True})
    assert next(n for n in full["workflow"]["graph"]["nodes"] if n["id"] == "c")["config"]["code"] == _CODE
    # And Rust does the same over Python's save.
    read = _body(_rust(rust, "get_workflow", {"workflow_id": "wf-t"}))["workflow"]
    assert _body(_rust(rust, "save_workflow", {"workflow_id": "wf-t", "graph": read["graph"]}))["workflow"]["name"] == "Again"
    _same(rust, "get_workflow", {"workflow_id": "wf-t", "include_code": True})


def test_refusals_are_alike(rust_store, account):
    rust = rust_store
    _saved(rust)
    moved = json.loads(json.dumps(_GRAPH))
    moved["nodes"][0]["x"] = 999  # the locked start
    wired = json.loads(json.dumps(_GRAPH))
    wired["edges"].append({"source": "t", "target": "s", "kind": "data", "source_pin": "text", "target_pin": "nope"})
    for name, args in [
        ("save_workflow", {"workflow_id": "wf-t", "graph": moved}),
        ("save_workflow", {"workflow_id": "wf-t", "graph": wired}),
        ("delete_workflow", {"workflow_id": "wf-t"}),
        ("delete_workflow", {"workflow_id": "nope"}),
        ("delete_workflow", {"workflow_id": "nope", "confirmed": True}),
        ("show_workflow", {"workflow_id": "nope"}),
        ("show_workflow", {"workflow_id": "wf-t", "group_id": "missing"}),
        ("show_workflow", {"workflow_id": "wf-t", "group_id": "g", "node_ids": ["s", "zz"], "note": "Here"}),
        ("restore_workflow_version", {"workflow_id": "wf-t", "version_id": "nope"}),
        ("copy_workflow_folder", {"owner_from": "local", "path": " ", "owner_to": "local"}),
        ("copy_workflow_folder", {"owner_from": "local", "path": "Nowhere", "owner_to": "local"}),
        ("edit_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c", "code": "x", "edits": [{"old": "a", "new": "b"}]}),
        ("edit_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c", "expected_sha": "stale", "code": "x"}),
        ("edit_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c", "revert": True}),
        ("create_workflow_from_template", {"template_id": "nope"}),
        ("delete_workflow_template", {"template_id": "builtin"}),
        ("clear_workflow_runs", {"workflow_id": "nope"}),
        ("stop_workflow", {"workflow_id": "nope"}),
        ("emit_workflow_trigger", {"trigger_id": " "}),
    ]:
        _same(rust, name, args)


def test_folders_and_copies_alike(rust_store, account):
    rust = rust_store
    _saved(rust)
    out = _body(_rust(rust, "copy_workflow_folder", {"owner_from": "local", "path": "Tests", "owner_to": "local", "parent_path": "Copies"}))
    assert out["ok"] is True and out["moved"] == 0 and out["workflows"][0]["key"] == "wf-t"
    copy = out["workflows"][0]["id"]
    assert _same(rust, "get_workflow", {"workflow_id": copy})["workflow"]["folder"] == "Copies/Tests"
    moved = _body(_rust(rust, "copy_workflow_folder", {"owner_from": "local", "path": "Copies/Tests", "owner_to": "local", "move": True}))
    assert moved["ok"] is True and moved["moved"] == 1 and moved["folder"] == "Tests (2)"
    _same(rust, "export_workflow_folder", {"owner": "local", "path": ""})
    _same(rust, "list_workflows", {})


def test_delete_needs_the_persons_yes(rust_store, account):
    rust = rust_store
    _saved(rust)
    asked = _body(_rust(rust, "delete_workflow", {"workflow_id": "wf-t"}))
    assert asked["needs_confirmation"] is True and "“Tools”" in asked["error"]
    assert _body(_rust(rust, "delete_workflow", {"workflow_id": "wf-t", "confirmed": True})) == {"ok": True, "id": "wf-t"}
    _same(rust, "get_workflow", {"workflow_id": "wf-t"})


def test_a_waited_run_of_value_nodes_is_alike(rust_store, account):
    rust = rust_store
    graph = {"nodes": [{"id": "t", "type": "input.text", "config": {"value": "hi"}}], "edges": []}
    assert _body(_rust(rust, "save_workflow", {"workflow_id": "wf-v", "graph": graph}))["ok"] is True
    ours = _body(_rust(rust, "run_workflow", {"workflow_id": "wf-v", "wait": True}))
    theirs = _body(_python("run_workflow", {"workflow_id": "wf-v", "wait": True}))
    keep = ("ok", "error", "id")
    assert {k: ours.get(k) for k in keep} == {k: theirs.get(k) for k in keep}
    started = _body(_rust(rust, "run_workflow", {"workflow_id": "wf-v"}))
    assert started["status"] == "running" and len(started["run_id"]) == 12


def test_a_custom_code_edit_waits_for_review_unless_the_chat_allows_everything(rust_store, account):
    rust = rust_store
    _saved(rust)
    edited = _body(_rust(rust, "edit_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c", "edits": [{"old": "'hi'", "new": "'yo'"}]}))
    assert edited["ok"] is True and "workflow" not in edited
    code = _body(_rust(rust, "get_workflow_node_code", {"workflow_id": "wf-t", "node_id": "c"}))
    assert code["approved"] is False and "'yo'" in code["code"]
    tested = _body(_rust(rust, "test_workflow_node", {"workflow_id": "wf-t", "node_id": "c", "dry_run": False}))
    assert tested.get("needs_review") is True and "Mine" in tested["hint"]
