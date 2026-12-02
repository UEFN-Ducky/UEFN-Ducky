"""The agents' Verse tools in Rust (``api/verse.rs`` ``tools()``) against
``backend/tools/verse/verse_diagnostics.py``: builds and pushes go to the stand-in
workflow server on 127.0.0.1, the UEFN listener to a dead port (never a running UEFN)."""

from __future__ import annotations

import json
import socket
import sys
from pathlib import Path
from typing import Any

import pytest

from backend.store.repos import settings

from .test_tools_core import first_text
from .test_verse_editor import _WorkflowServer

# A Mac has no UEFN: its Verse tools point the person at their PC's Ducky.
pytestmark = pytest.mark.skipif(sys.platform == "darwin", reason="UEFN runs on Windows; a Mac points at the PC")

TOOLS = ("workspace_list_verse_errors", "workspace_open_verse_file", "workspace_compile_verse", "workspace_push_verse_changes")
NOT_CONNECTED = "UEFN Workflow Server not connected — open the project in UEFN, then retry once"


@pytest.fixture
def server(monkeypatch):
    """Started before the Rust backend, which reads the ports when it starts."""
    stand_in = _WorkflowServer()
    monkeypatch.setenv("DUCKY_VERSE_WORKFLOW_PORT", str(stand_in.port))
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        monkeypatch.setenv("PORT", str(probe.getsockname()[1]))
    yield stand_in
    stand_in.close()


@pytest.fixture
def rust(server, rust_store):
    status, reply = rust_store.request("/__rs/tools/list")
    names = {row["name"] for row in reply.get("tools") or []} if status == 200 else set()
    if not set(TOOLS) <= names:
        pytest.skip("api::verse::tools() is not in tools::table() yet")
    return rust_store


@pytest.fixture
def island(tmp_path) -> Path:
    root = tmp_path / "Smash"
    (root / "Content").mkdir(parents=True)
    (root / "Smash.uefnproject").write_text(json.dumps({"plugins": [{"name": "SmashMount", "bIsRoot": True}]}), encoding="utf-8")
    settings.replace_all({"uefn_project_root": str(root)}, {})
    return root


def _call(rust, name: str, args: dict[str, Any], root: Path | None = None) -> dict[str, Any]:
    identity = {"project_root": str(root)} if root else {}
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": identity})
    assert status == 200, reply
    return reply


def _said(reply: dict[str, Any]) -> Any:
    return json.loads(first_text(reply))


def test_the_editor_switch_off_refuses(rust, island):
    settings.replace_all({"uefn_project_root": str(island), "verse_editor_enabled": False}, {})
    for name, args in (("workspace_list_verse_errors", {}), ("workspace_open_verse_file", {"relative_path": "a.verse"})):
        reply = _call(rust, name, args)
        assert reply["isError"] and first_text(reply) == f"Error executing tool {name}: Verse editor is disabled"


def test_a_folder_project_has_no_verse(rust, tmp_path):
    folder = tmp_path / "repo"
    folder.mkdir()
    (folder / "game.uproject").write_text("{}", encoding="utf-8")
    assert _said(_call(rust, "workspace_list_verse_errors", {}, folder)) == {
        "ok": True, "folder_project": True, "files": [], "note": "Folder project: no Verse to check."}


def test_an_island_with_nothing_stale_answers_its_cache(rust, island):
    said = _said(_call(rust, "workspace_list_verse_errors", {"rescan": False}, island))
    assert said["files"] == [] and said["project_root"].lower() == str(island).lower()
    assert said["note"].startswith("Offline LSP scan.")


def test_only_verse_files_open(rust, island):
    reply = _call(rust, "workspace_open_verse_file", {"relative_path": "Content/a.txt"}, island)
    assert reply["isError"] and first_text(reply).endswith("Only .verse files are supported")
    said = _said(_call(rust, "workspace_open_verse_file", {"relative_path": "Content\\Game\\a.verse", "line": 0, "column": 3}, island))
    assert said["path"] == "Content/Game/a.verse" and (said["line"], said["column"]) == (0, 3)
    assert Path(said["absolute"]) == island / "Content" / "Game" / "a.verse"


def test_a_build_goes_to_the_workflow_server(rust, server, island):
    said = _said(_call(rust, "workspace_compile_verse", {}, island))
    assert said["compile"] == {"success": True, "errors": []}
    assert server.asked == [("compileProject", {})]
    assert said["verse_directory"] == "/SmashMount/_Verse"
    assert said["verse_classes"]["directory"] == "/SmashMount/_Verse"  # the listener is a dead port
    assert said["diagnostics"]["files"] == [] and said["next"].startswith("Compile OK")


def test_no_workflow_server_refuses_the_build_and_the_push(rust, server, island):
    server.close()
    reply = _call(rust, "workspace_compile_verse", {}, island)
    assert reply["isError"] and "Verse Workflow Server not connected (UEFN not open or Verse build unavailable). Do NOT retry compile." in first_text(reply)
    assert _said(_call(rust, "workspace_push_verse_changes", {}, island)) == {"ok": False, "error": NOT_CONNECTED}


def test_a_push_waits_for_uefn_to_allow_it(rust, server, island):
    reply = _call(rust, "workspace_push_verse_changes", {}, island)
    assert reply["isError"] and "UEFN is not ready to push Verse changes." in first_text(reply)
    _call(rust, "workspace_compile_verse", {}, island)  # the stand-in allows pushes after a build
    said = _said(_call(rust, "workspace_push_verse_changes", {}, island))
    assert said["message"] == "pushed True" and server.asked[-1] == ("pushChanges", True)
    assert said["status"]["connected"] is True
