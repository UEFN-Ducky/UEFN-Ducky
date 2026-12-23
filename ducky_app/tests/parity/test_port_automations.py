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


def test_a_picker_asks_the_window_and_says_when_there_is_none(rust_store, tmp_path):
    """The file dialogs are the window's (``port_window/pick.rs``). This backend has none: it
    says so at once instead of waiting for a pick nobody can make."""
    none = "No window to open the picker from"
    status, reply = rust_store.call("pick_workflow_files", "image", True)
    assert (status, reply["result"]) == (200, {"ok": False, "error": none, "files": []})
    status, reply = rust_store.call("pick_workflow_folder")
    assert (status, reply["result"]) == (200, {"ok": False, "error": none, "folder": ""})
    # An answer an agent queued is taken before any window is asked.
    shots = [tmp_path / "a.png", tmp_path / "b.mp3"]
    for shot in shots:
        shot.write_bytes(b"x")
    for several, taken in ((True, shots), (False, shots[:1])):
        _ok(rust_store, "queue_file_pick", [str(s) for s in shots], False)
        files = _ok(rust_store, "pick_workflow_files", "any", several)["files"]
        assert [f["path"] for f in files] == [str(s) for s in taken] and all(f["url"] for f in files), files
        assert [f["kind"] for f in files] == ["image", "audio"][: len(taken)]


def _seed_signed_out(prefix: str) -> None:
    """Workflows made while signed out: two docs (one with a saved version and a run log), a folder."""
    from backend.automations import owned
    from backend.store.repos import workflows as runtime
    from backend.uefn_plugins import scopes

    out = scopes.personal_scope(scopes.LOCAL)
    for n, folder in ((1, f"{prefix}/Inner"), (2, "")):
        doc = {"id": f"{prefix.lower()}-wf-{n}", "name": f"{prefix} {n}", "description": "d", "enabled": True, "folder": folder,
               "graph": _cron_graph(0), "updated": 1000.0 + n}
        owned.write(out, doc, versions=(doc,) if n == 1 else ())
    run = {"id": "run-1", "ok": True, "outputs": {"answer": "ticked"}, "started": 5.0}
    runtime.runtime_put(scopes.LOCAL, f"{prefix.lower()}-wf-1", runs=owned._seal([run], scopes.LOCAL), last_run=5.0, run_here=True)
    owned.write_folders(out, [f"{prefix}/Empty"])


def _imported(backend: Any, prefix: str) -> Any:
    """What one import left, ids without their prefix: each workflow, its runs and versions, the folders."""
    tag = f"{prefix.lower()}-"
    rows = []
    for n in (1, 2):
        wf = _ok(backend, "get_workflow", f"{tag}wf-{n}")["workflow"]
        versions = _ok(backend, "list_workflow_versions", f"{tag}wf-{n}")["versions"]
        rows.append({"wf": {k: v for k, v in wf.items() if k not in ("id", "name", "folder", "updated")}, "folder": wf["folder"].replace(prefix, "X"),
                     "versions": [{k: v for k, v in ver.items() if k not in ("id", "saved_at", "name")} for ver in versions]})
    folders = [f.replace(prefix, "X") for f in _ok(backend, "workflow_owners", False)["owners"][0]["folders"] if f.startswith(prefix)]
    return rows, folders


def test_signed_out_workflows_move_into_the_account_alike(python, rust_store, account):
    rust = rust_store
    if account == "_local":
        _both(python, rust, "import_local_workflows")  # nothing to move while signed out
        return
    _seed_signed_out("P")
    assert _ok(python, "workflow_owners", False)["localImport"] == 2
    theirs = _ok(python, "import_local_workflows")
    _seed_signed_out("R")
    assert _ok(rust, "workflow_owners", False)["localImport"] == 2
    ours = _ok(rust, "import_local_workflows")
    assert ours == theirs == {"ok": True, "moved": 2}
    assert _imported(python, "R") == _imported(python, "P")  # Python reads what Rust moved as what it moved
    assert _imported(rust, "R") == _imported(python, "P")
    _both(python, rust, "workflow_owners", False)  # nothing left signed out: localImport 0
    _both(python, rust, "import_local_workflows")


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
