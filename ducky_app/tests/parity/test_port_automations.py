"""Automations on both backends: the workflow methods ported last (owners, sync, folder
copy, pickers), and the scheduler firing a due workflow to the same run record. Tests
taking ``account`` run signed out and signed in."""

from __future__ import annotations

import time
from typing import Any

from frontend.ui_web.call_pools import CACHE_TTL_S

from .parity_harness import plain
from .test_workflows_run import _summary


def _both(python: Any, rust: Any, method: str, *args: Any) -> Any:
    theirs, ours = plain(python.call(method, *args)), plain(rust.call(method, *args))
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    assert theirs[0] == 200, theirs
    return theirs[1]["result"]


def _ok(backend: Any, method: str, *args: Any) -> Any:
    status, reply = plain(backend.call(method, *args))
    assert status == 200 and reply["ok"] is True and reply["result"].get("ok", True) is True, (method, args, reply)
    return reply["result"]


def _tick_rust(rust: Any) -> list[str]:
    status, reply = rust.request("/__rs/automations/tick", {})
    assert status == 200 and "started" in reply, reply
    return reply["started"]


def _tick_python() -> list[str]:
    from backend.automations import scheduler

    started = scheduler._tick()
    for thread in started:
        thread.join(30)
    return [t.name for t in started]


def _cron_graph(seconds: Any = 1) -> dict[str, Any]:
    return {"nodes": [{"id": "c", "type": "start.cron", "config": {"interval_seconds": seconds}},
                      {"id": "out", "type": "flow.output", "config": {"outputs": [{"name": "answer", "value": "ticked"}]}}],
            "edges": [{"source": "c", "target": "out"}]}


def _runs(backend: Any, wid: str) -> list[dict[str, Any]]:
    return _ok(backend, "get_workflow", wid)["workflow"].get("runs") or []


def test_owners_sync_and_import_are_alike(python, rust_store, account):
    rust = rust_store
    _ok(python, "save_workflow", {"id": "wf-a", "name": "A", "folder": "Tests/Smoke", "graph": _cron_graph(0)})
    _ok(rust, "add_workflow_folder", "local", "Empty/Inner")
    owners = _both(python, rust, "workflow_owners", False)
    assert [o["id"] for o in owners["owners"]] == ["local"] and "Empty/Inner" in owners["owners"][0]["folders"]
    _both(python, rust, "workflow_owners", True)
    _both(python, rust, "workflow_sync", False, "", False)
    _both(python, rust, "workflow_sync", True, "", True)
    _both(python, rust, "workflow_sync", False, "space-x", False)
    _both(python, rust, "import_local_workflows")


def test_folder_copy_and_move_are_alike(python, rust_store, account):
    rust = rust_store
    _ok(python, "save_workflow", {"id": "wf-a", "name": "A", "folder": "Tests", "graph": _cron_graph(0)})
    _ok(python, "save_workflow", {"id": "wf-b", "name": "B", "folder": "Tests/Inner", "graph": _cron_graph(0)})
    theirs = _ok(python, "copy_workflow_folder", "local", "Tests", "local", "Copies")
    ours = _ok(rust, "copy_workflow_folder", "local", "Tests", "local", "Copies")
    assert (theirs["folder"], ours["folder"]) == ("Copies/Tests", "Copies/Tests (2)")
    shape = lambda out: (out["owner"], out["outside"], out["moved"], sorted((w["key"], w["name"]) for w in out["workflows"]))  # noqa: E731
    assert shape(ours) == shape(theirs)
    _both(python, rust, "export_workflow_folder", "local", "Copies")
    assert _ok(python, "copy_workflow_folder", "local", "Copies/Tests", "local", "", True)["folder"] == "Tests (2)"
    assert _ok(rust, "copy_workflow_folder", "local", "Copies/Tests (2)", "local", "", True)["folder"] == "Tests (2) (2)"  # free_folder adds to the name it moves
    _both(python, rust, "copy_workflow_folder", "local", "Tests", "local", "", True)  # already there
    _both(python, rust, "copy_workflow_folder", "local", "", "local")
    _both(python, rust, "copy_workflow_folder", "elsewhere", "Tests", "local")
    _both(python, rust, "export_workflow_folder", "local", "")
    time.sleep(CACHE_TTL_S)  # the app keeps a list read for a second
    _both(python, rust, "list_workflows")


def test_pickers_answer_alike(python, rust_store, tmp_path):
    rust = rust_store
    _both(python, rust, "pick_workflow_folder")
    _both(python, rust, "pick_workflow_files", "image", False)
    shots = [tmp_path / "a.png", tmp_path / "b.glb"]
    for shot in shots:
        shot.write_bytes(b"x")
    picked = []
    for backend in (python, rust):
        _ok(backend, "queue_file_pick", [str(s) for s in shots], False)
        files = _ok(backend, "pick_workflow_files", "any", True)["files"]
        picked.append([{**f, "url": bool(f.get("url"))} for f in files])
    assert picked[1] == picked[0] and [f["kind"] for f in picked[0]] == ["image", "mesh"]


def test_create_list_run_and_disable_alike(python, rust_store):
    rust = rust_store
    _ok(rust, "save_workflow", {"id": "wf-now", "name": "Now", "graph": _cron_graph(3600)})
    _both(python, rust, "list_workflows")
    theirs = _summary(_ok(python, "run_workflow", "wf-now"))
    ours = _summary(_ok(rust, "run_workflow", "wf-now"))
    assert ours == theirs and theirs["outputs"] == {"answer": "ticked"}
    _ok(python, "clear_workflow_runs", "wf-now")
    _ok(rust, "save_workflow", {"id": "wf-off", "name": "Off", "enabled": False, "graph": _cron_graph(1)})
    assert _tick_python() == [] and _tick_rust(rust) == []  # wf-now ran just now; wf-off is off
    time.sleep(CACHE_TTL_S)
    _both(python, rust, "list_workflows")


def test_a_due_schedule_fires_to_the_same_run_record(python, rust_store):
    rust = rust_store
    _ok(python, "save_workflow", {"id": "wf-tick", "name": "Tick", "graph": _cron_graph(1)})
    assert len(_tick_python()) == 1
    (theirs,) = _runs(python, "wf-tick")
    _ok(python, "clear_workflow_runs", "wf-tick")
    time.sleep(1.2)  # the interval passed since Python's run
    assert _tick_rust(rust) == ["wf-tick"]
    deadline = time.monotonic() + 20
    while not _runs(rust, "wf-tick") and time.monotonic() < deadline:
        time.sleep(0.2)
    (ours,) = _runs(rust, "wf-tick")
    assert _summary(ours) == _summary(theirs) and theirs["ok"] is True
    assert sorted(ours) == sorted(theirs)
    assert ours.get("starter_id", ours.get("starter")) == theirs.get("starter_id", theirs.get("starter"))
