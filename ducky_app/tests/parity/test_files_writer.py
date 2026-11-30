"""The write pipeline: the same answer, the same refusal and the same files on disk from
both backends, on a fixture project. Rust runs the change through ``/__rs/files/apply``
(``files/mod.rs``); Python through ``ProjectWriter`` with the production path resolver."""

from __future__ import annotations

import os
import shutil
from pathlib import Path
from typing import Any

import pytest

_FILES = {"Content/a.verse": "a := 1\n", "Content/Verse/b.verse": "b := 2\n", "notes.txt": "hi\n"}
_NOT_LENT = "The person did not lend this folder."
_LANE = {"conv_id": "member-1", "lane": ["Content/Verse/**"], "leader_conv_id": "lead-1"}

_CASES: list[dict[str, Any]] = [
    {"path": "Content/a.verse", "content": "a := 2\nmore\n"},
    {"path": " ./Content\\new.verse ", "content": "new\n", "op": "create"},
    {"path": "Content/a.verse", "content": "x", "op": "create"},
    {"path": "../outside.txt", "content": "x"},
    {"path": "", "content": "x"},
    {"path": "OUTSIDE", "content": "x"},  # a full path beside the project
    {"path": ".env", "content": "KEY=1"},
    {"path": "Content/secret/k.txt", "content": "x", "rules": ["Content/secret"]},
    {"path": "Content/a.verse", "content": "x", "expected_hash": "0000000000000000"},
    {"path": "Content/b.verse", "content": "x", "ctx": _LANE},
    {"path": "Content/Verse/c.verse", "content": "x", "ctx": _LANE},
    {"path": "Content/Verse/b.verse", "content": "x", "ctx": _LANE, "mode": "shadow"},
    {"path": "Content/Verse/a.verse", "from": "Content/a.verse", "op": "rename", "ctx": _LANE},
    {"path": "Content/Verse/moved.verse", "from": "Content/Verse/b.verse", "op": "rename", "ctx": _LANE},
]


def _fixture(root: Path) -> None:
    shutil.rmtree(root, ignore_errors=True)
    for rel, text in _FILES.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8", newline="")


def _disk(root: Path) -> dict[str, str]:
    return {p.relative_to(root).as_posix(): p.read_text(encoding="utf-8") for p in sorted(root.rglob("*")) if p.is_file()}


@pytest.fixture
def project(tmp_path, rust_store, monkeypatch):
    from backend.bridge import client
    from backend.workspace import ai_ignore, lanes, run_folders

    root = Path(os.path.realpath(tmp_path / "work" / "Isle"))
    monkeypatch.setattr(client, "workspace_roots", lambda: [str(root)])
    monkeypatch.setattr(client, "_recent_project_roots", lambda: [])
    monkeypatch.setattr(run_folders, "granted", lambda: [])
    monkeypatch.setattr(run_folders, "ask_to_lend", lambda _full: _NOT_LENT)
    lanes.reset_for_tests()
    lanes.set_project_roots_source(lambda: [str(root)])
    yield root, rust_store, ai_ignore
    lanes.reset_for_tests()


def _case(case: dict[str, Any], root: Path) -> dict[str, Any]:
    path = str(root.parent / "outside.txt") if case["path"] == "OUTSIDE" else case["path"]
    return {"op": "write", "content": "", "from": "", "expected_hash": None, "tool": "", "mode": "enforce", "rules": [], "ctx": None, **case, "path": path,
            "root": str(root)}  # Rust's probe writes in the project it is given


def _python(case: dict[str, Any], root: Path, ai_ignore: Any, monkeypatch: Any) -> dict[str, Any]:
    from backend.bridge.client import resolve_workspace_path
    from backend.workspace import identity, lanes
    from backend.workspace.identity import RunContext
    from backend.workspace.writer import ProjectWriter

    policy = ai_ignore.IgnorePolicy((*ai_ignore.BUILTIN_RULES, *case["rules"]), (str(root),))
    monkeypatch.setattr(ai_ignore, "current_policy", lambda: policy)
    writer = ProjectWriter(
        root_resolver=lambda: str(root),
        path_resolver=resolve_workspace_path,
        policies=[lanes.LanePolicy(mode=lambda: case["mode"])],
    )
    ctx = case["ctx"]
    token = identity.bind(RunContext(
        conv_id=ctx["conv_id"], lane=tuple(ctx["lane"]), leader_conv_id=ctx["leader_conv_id"],
    )) if ctx else None
    try:
        if case["op"] in ("write", "create"):
            result = writer.write_text(case["path"], case["content"], op=case["op"], expected_hash=case["expected_hash"], tool=case["tool"])
        else:
            src, dst = writer.abs_path(case["from"]), writer.abs_path(case["path"])
            result = writer.path_op(case["op"], case["path"], source=case["from"], tool=case["tool"], perform=lambda: os.rename(src, dst))
        return {"ok": True, "result": result.to_payload()}
    except Exception as exc:  # noqa: BLE001 - the refusal is the answer
        return {"ok": False, "error": str(exc)}
    finally:
        if token is not None:
            identity.reset(token)


@pytest.mark.parametrize("index", range(len(_CASES)))
def test_a_change_lands_or_is_refused_the_same(project, monkeypatch, index) -> None:
    root, rust, ai_ignore = project
    case = _case(_CASES[index], root)
    _fixture(root)
    theirs = _python(case, root, ai_ignore, monkeypatch), _disk(root)
    _fixture(root)
    status, ours = rust.request("/__rs/files/apply", case)
    assert status == 200
    assert (ours, _disk(root)) == theirs, f"{case}:\n rust   {ours}\n python {theirs[0]}"


def test_a_write_outside_the_project_is_refused_with_pythons_message(project, monkeypatch) -> None:
    root, rust, _ = project
    _fixture(root)
    status, ours = rust.request("/__rs/files/apply", _case({"path": "../outside.txt", "content": "x"}, root))
    assert (status, ours) == (200, {"ok": False, "error": "Path escapes workspace root: '../outside.txt'"})
    assert not (root.parent / "outside.txt").exists()
