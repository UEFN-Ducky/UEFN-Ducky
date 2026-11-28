"""What a changeset revert asks of Verse in Rust (``verse_editor/revert.rs``): the steps
that drop a deleted ``.verse`` file's device match ``workspace/verse_cleanup.py``, and the
builds go to a stand-in workflow server on 127.0.0.1 (never a running UEFN)."""

from __future__ import annotations

import os
import time
from typing import Any

import pytest

from .test_verse_editor import _WorkflowServer


@pytest.fixture
def server(monkeypatch):
    """Started before the Rust backend, which reads the port when it starts."""
    stand_in = _WorkflowServer()
    monkeypatch.setenv("DUCKY_VERSE_WORKFLOW_PORT", str(stand_in.port))
    yield stand_in
    stand_in.close()


@pytest.fixture
def rust(server, rust_store):
    return rust_store


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/verse_revert/{what}", body)
    assert status == 200, (what, reply)
    return reply


@pytest.mark.parametrize(
    "rel_path,source",
    [
        ("Content/Verse/SnakeGame/game.verse", "class snake_game_device:\nclass\tother_device<public>:\n"),
        ("content\\top.verse", "class top_level_device:\n"),
        ("/Verse/plain.verse", "  class nested_device:\nclass _device:\nx := 1\n"),
    ],
)
def test_a_deleted_device_file_asks_uefn_the_same_steps(rust, monkeypatch, rel_path, source):
    from backend.workspace.verse_cleanup import revert_uefn_for_deleted_verse

    posted: list[dict] = []
    monkeypatch.setattr(
        "backend.workspace.plugin_revert.post_inverse_step",
        lambda cmd, params, program="uefn": posted.append({"command": cmd, "params": dict(params)}),
    )
    root = os.path.join(os.path.abspath(os.sep), "islands", "ExampleProject1")
    revert_uefn_for_deleted_verse(rel_path, source, root)
    theirs = _probe(rust, "deleted_verse", rel_path=rel_path, source=source, writer_root=root)
    assert theirs == {"ok": True, "steps": posted}


def test_a_build_before_a_redo_goes_to_the_workflow_server(rust, server):
    assert _probe(rust, "compile_now") == {"ok": True, "result": {"success": True, "errors": []}}
    assert server.asked == [("compileProject", {})]


def test_a_kicked_build_answers_at_once_and_still_runs(rust, server):
    assert _probe(rust, "kick") == {"ok": True}
    deadline = time.monotonic() + 10
    while not server.asked and time.monotonic() < deadline:
        time.sleep(0.05)
    assert server.asked == [("compileProject", {})]


def test_no_workflow_server_is_an_error_not_a_hang(rust, server):
    server.close()
    begun = time.monotonic()
    assert _probe(rust, "compile_now") == {"ok": False, "error": "Verse Workflow Server not connected"}
    assert time.monotonic() - begun < 10
