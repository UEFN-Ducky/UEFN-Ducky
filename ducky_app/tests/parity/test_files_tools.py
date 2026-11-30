"""The agent tools on R3's file code (``files/tools.rs``): ``workspace_move_file``,
``workspace_delete_file``, ``changeset_revert`` and ``changeset_export`` answer and leave
the disk as Python's do. Rust runs them through ``/__rs/files/tool``. The project is a
plain folder, so no editor is asked: the editor parts are the Rust unit tests' (a
stand-in editor), never a real island or the running UEFN."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from .test_files_journal import _drop_ledger, _norm
from .test_tools_core import _files, _reset, project, python_call  # noqa: F401 - project is a fixture
from .test_verse_editor_revert import rust, server  # noqa: F401 - fixtures: the stand-in workflow server

_AGENT = {"conv_id": "c1", "run_id": "run-1"}


def rust_tool(rust: Any, root: Path, name: str, args: dict[str, Any], **who: str) -> dict[str, Any]:
    status, reply = rust.request("/__rs/files/tool", {"name": name, "args": args, "identity": {"project_root": str(root), **who}})
    assert status == 200, reply
    return reply


@pytest.fixture
def selected(project, monkeypatch):  # noqa: F811 - the fixture
    """Python's file and template tools act on the project selected in Settings (Rust's get
    it in the call's identity): the test's project is the selected one there. The write
    pipeline keeps the test's env roots."""
    from frontend.project_kind import project_root_path
    from frontend.ui_web import project_files

    monkeypatch.setattr(project_files, "_project_root", lambda: project_root_path(str(project)))
    return project


def _payload(result: dict[str, Any]) -> Any:
    text = result["content"][0]["text"]
    try:
        return {"error": result.get("isError", False), "body": _norm(json.loads(text))}
    except ValueError:
        return {"error": result.get("isError", False), "body": text}


@pytest.mark.parametrize("name,args", [
    ("workspace_move_file", {"source": "src/a.py", "destination": "src/c.py"}),
    ("workspace_move_file", {"source": "notes.md", "destination": "src/notes2.md"}),
    ("workspace_move_file", {"source": "notes.md", "destination": "src/notes.md"}),
    ("workspace_move_file", {"source": "missing.txt", "destination": "src/missing.txt"}),
    ("workspace_move_file", {"source": "", "destination": "x.txt"}),
    ("workspace_move_file", {"source": ".env", "destination": "env.txt"}),
    ("workspace_delete_file", {"relative_path": "src/a.py"}),
    ("workspace_delete_file", {"path": "src"}),
    ("workspace_delete_file", {"relative_path": ".env"}),
    ("workspace_delete_file", {"relative_path": "missing.txt"}),
], ids=lambda v: v if isinstance(v, str) else json.dumps(v)[:60])
def test_move_and_delete(project, selected, rust_store, name, args) -> None:  # noqa: F811 - the fixture
    start = _files(project)
    theirs = python_call(name, args)
    python_disk = _files(project)
    _reset(project, start)
    ours = rust_tool(rust_store, project, name, args)
    assert _payload(ours) == _payload(theirs), f"\nrust   {ours}\npython {theirs}"
    assert _files(project) == python_disk


@pytest.fixture
def journaled(project, monkeypatch):  # noqa: F811 - the fixture
    """Python's changeset tools read the production ledger key through the runtime writer."""
    from backend.bridge.client import resolve_workspace_path
    from backend.tools.core import changesets
    from backend.workspace import runtime
    from backend.workspace.journal import FileChangeJournal
    from backend.workspace.writer import ProjectWriter
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    writer = ProjectWriter(root_resolver=lambda: str(project), path_resolver=resolve_workspace_path, journal=FileChangeJournal(_changesets_storage))
    monkeypatch.setattr(runtime, "get_writer", lambda: writer)
    monkeypatch.setattr(changesets, "get_writer", lambda: writer)  # bound by name there
    return project


def _seed(rust: Any, root: Path, start: dict[str, bytes]) -> None:
    """One agent run, written by Rust's pipeline, on a fresh disk and ledger."""
    _reset(root, start)
    _drop_ledger(root)
    status, reply = rust.request("/__rs/tools/call/workspace_write_file",
                                 {"args": {"relative_path": "notes.md", "content": "agent\n"}, "identity": {"project_root": str(root), **_AGENT}})
    assert status == 200 and not reply.get("isError"), reply


@pytest.mark.parametrize("name,args", [
    ("changeset_export", {"run_id": "run-1"}),
    ("changeset_export", {"run_id": "no-such-run"}),
    ("changeset_revert", {"run_id": "run-1"}),
    ("changeset_revert", {"run_id": "run-1", "seq": 1}),
    ("changeset_revert", {"run_id": "run-1", "program": "blender"}),
], ids=lambda v: v if isinstance(v, str) else json.dumps(v)[:60])
def test_changeset_revert_and_export(journaled, rust_store, name, args) -> None:
    root = journaled
    start = _files(root)
    _seed(rust_store, root, start)
    theirs = python_call(name, args)
    python_disk = _files(root)
    _seed(rust_store, root, start)
    ours = rust_tool(rust_store, root, name, args)
    assert _payload(ours) == _payload(theirs), f"\nrust   {ours}\npython {theirs}"
    assert _files(root) == python_disk


def test_a_verse_revert_builds_once_on_the_workflow_server(tmp_path, server, rust) -> None:  # noqa: F811 - fixtures
    """A revert that touched `.verse` kicks one build, sent to the stand-in on 127.0.0.1."""
    import time

    root = tmp_path / "Isle"
    (root / "Content" / "Verse").mkdir(parents=True)
    step = {"path": "Content/Verse/a.verse", "op": "create", "content": "x := 1\n", "ctx": _AGENT}
    status, reply = rust.request("/__rs/files/journal", {"root": str(root), "steps": [step], "then": [{"what": "revert_run", "run_id": "run-1"}]})
    assert status == 200 and reply["then"][0]["reverted"] == [1], reply
    assert not (root / "Content" / "Verse" / "a.verse").exists()
    deadline = time.monotonic() + 10
    while not server.asked and time.monotonic() < deadline:
        time.sleep(0.05)
    time.sleep(0.3)  # a second build would land by now
    assert server.asked == [("compileProject", {})]


def test_only_the_runs_chat_reverts_it(journaled, rust_store) -> None:
    root = journaled
    _seed(rust_store, root, _files(root))
    other = rust_tool(rust_store, root, "changeset_revert", {"run_id": "run-1"}, conv_id="c2", run_id="run-2")
    assert other["isError"] and "can revert run 'run-1'" in other["content"][0]["text"]
    own = json.loads(rust_tool(rust_store, root, "changeset_revert", {"run_id": "run-1"}, **_AGENT)["content"][0]["text"])
    assert own["ok"] and own["reverted"] == [1]
