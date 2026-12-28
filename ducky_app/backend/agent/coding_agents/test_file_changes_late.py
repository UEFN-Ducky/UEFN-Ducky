"""Ducky is behind its agents: a call handled after the next edit has landed never takes that
edit's card, and another chat's lines never become this agent's."""
import os

import pytest

from backend.agent.coding_agents.file_changes import TurnFileChanges
from backend.agent.coding_agents.test_file_changes import env, event  # noqa: F401 — env is a fixture
from backend.workspace import runtime
from backend.workspace.identity import RunContext
from backend.workspace.writer import ProjectWriter

START = "one\ntwo\nthree\nfour\n"


@pytest.fixture(params=["folder", "repository"])
def place(request, env, tmp_path):  # noqa: F811
    root, ledger, ctx = env
    if request.param == "folder":
        root = tmp_path / "Island"
        root.mkdir()
    (root / "a.txt").write_bytes(START.encode())
    (root / "b.txt").write_bytes(b"theirs\n")
    runtime.reset_for_tests(ProjectWriter.for_root(str(root), journal=ledger))
    return root, ledger, ctx


def put(path, text):
    path.write_bytes(text.encode())


def done(tracker, name, args, call, **tool):
    row = event("tool_done", name, args, id=call)
    row["tool"].update(tool)
    tracker.process(row)
    return row["tool"]["fileEdits"]


def swap(path, old, new):
    return {"file_path": str(path), "old_string": old, "new_string": new}


def entries(ledger, root, run="turn"):
    try:
        return ledger.get_run(run, project_root=str(root))["entries"]
    except ValueError:
        return []


@pytest.mark.parametrize("read", [("Read", "docs/1.md"), ("Read", "a.txt"), ("mcp__uefn__workspace_read_file", "a.txt")])
@pytest.mark.parametrize("strings", [True, False])
def test_an_edit_that_landed_before_a_read_was_handled_keeps_its_card(place, read, strings):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(file, START.replace("two", "TWO"))
    assert done(tracker, read[0], {"file_path": read[1]}, "read") == []
    args = swap(file, "two", "TWO") if strings else {"file_path": str(file)}
    [edit] = done(tracker, "Edit", args, "edit")
    assert (edit["before"], edit["after"]) == (START, START.replace("two", "TWO"))
    assert (edit["linesAdded"], edit["linesRemoved"]) == (1, 1)
    assert [e["path"] for e in entries(ledger, root)] == ["a.txt"]
    assert done(tracker, "Edit", args, "edit") == []  # the same call told twice
    tracker.close("done")
    assert ledger.revert_entry("turn", 1, project_root=str(root))["ok"]
    assert file.read_bytes() == START.encode()


def test_a_new_file_that_landed_early_keeps_its_card(place):
    root, ledger, ctx = place
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(root / "new.txt", "new\n")
    done(tracker, "Grep", {"path": "docs", "pattern": "x"}, "read")
    [edit] = done(tracker, "Write", {"file_path": "new.txt", "content": "new\n"}, "write")
    assert (edit["kind"], edit["before"], edit["after"]) == ("create", "", "new\n")


def test_two_edits_that_landed_early_each_keep_their_own_lines(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    middle, end = START.replace("two", "TWO"), START.replace("two", "TWO").replace("four", "FOUR")
    put(file, end)
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    [first] = done(tracker, "Edit", swap(file, "two", "TWO"), "e1")
    [second] = done(tracker, "Edit", swap(file, "four", "FOUR"), "e2")
    assert [(e["before"], e["after"]) for e in (first, second)] == [(START, middle), (middle, end)]
    tracker.close("done")
    assert ledger.revert_run("turn", project_root=str(root))["ok"]
    assert file.read_bytes() == START.encode()


def test_a_second_edit_landing_before_the_first_is_handled_loses_neither(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(file, START.replace("two", "TWO"))
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    first = file.stat()
    put(file, START.replace("two", "TWO").replace("four", "FOUR"))
    os.utime(file, ns=(first.st_atime_ns, first.st_mtime_ns))  # both within one tick of the clock, as on a fast PC
    assert (file.stat().st_mtime_ns, file.stat().st_size) == (first.st_mtime_ns, first.st_size)
    [edit] = done(tracker, "Edit", swap(file, "two", "TWO"), "e1")
    assert edit["before"] == START and "TWO" in edit["after"] and "FOUR" in edit["after"]


def test_another_chats_lines_in_the_same_file_are_not_this_agents(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    theirs = START.replace("one", "THEIRS")
    put(file, theirs)
    assert done(tracker, "Read", {"file_path": str(file)}, "read") == []  # a read never claims
    put(file, theirs.replace("two", "TWO"))
    [edit] = done(tracker, "Edit", {"file_path": str(file)}, "edit")
    assert (edit["before"], edit["after"]) == (theirs, theirs.replace("two", "TWO"))


@pytest.mark.parametrize("theirs_journaled", [True, False])
def test_another_chats_lines_stay_out_also_when_the_read_is_late(place, theirs_journaled):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    other = TurnFileChanges(str(root), RunContext(run_id="turn-b", conv_id="chat-b", coding_agent="claude"), ledger)
    theirs = START.replace("one", "THEIRS")
    put(file, theirs)
    if theirs_journaled:
        assert done(other, "Edit", swap(file, "one", "THEIRS"), "b")
    put(file, theirs.replace("two", "TWO"))
    done(tracker, "Read", {"file_path": str(file)}, "read")
    [edit] = done(tracker, "Edit", swap(file, "two", "TWO"), "edit")
    assert (edit["linesAdded"], edit["linesRemoved"]) == (1, 1)
    assert edit["after"] == edit["before"].replace("two", "TWO")
    ledger.revert_run("turn", project_root=str(root))  # refused or not, their line stays
    assert "THEIRS" in file.read_text(encoding="utf-8")


def test_an_edit_on_another_chats_line_shows_only_the_last_step(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(file, START.replace("two", "MINE"))  # they wrote THEIRS over 'two', this agent MINE over THEIRS
    done(tracker, "Read", {"file_path": str(file)}, "read")
    [edit] = done(tracker, "Edit", swap(file, "THEIRS", "MINE"), "edit")
    assert (edit["before"], edit["after"]) == (START.replace("two", "THEIRS"), START.replace("two", "MINE"))


def test_a_mixed_change_with_nothing_to_tell_it_apart_is_not_claimed(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    other = TurnFileChanges(str(root), RunContext(run_id="turn-b", conv_id="chat-b", coding_agent="codex"), ledger)
    put(file, START.replace("one", "THEIRS"))
    assert done(other, "Edit", {"file_path": str(file)}, "b")
    put(file, START.replace("one", "THEIRS").replace("two", "TWO"))
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    assert done(tracker, "file_change", {"paths": [str(file)]}, "edit") == []


def test_another_file_and_a_failed_edit_are_never_credited(place):
    root, ledger, ctx = place
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(root / "b.txt", "changed by another chat\n")
    done(tracker, "Read", {"file_path": str(root / "b.txt")}, "read")
    assert done(tracker, "Edit", swap(root / "b.txt", "x", "y"), "failed", status="error") == []
    assert done(tracker, "Read", {"file_path": str(root / "b.txt")}, "again") == []
    put(root / "a.txt", START.replace("two", "TWO"))
    edits = done(tracker, "Edit", swap(root / "a.txt", "two", "TWO"), "edit")
    assert [e["path"].rsplit("/", 1)[-1] for e in edits] == ["a.txt"]
    assert [e["path"] for e in entries(ledger, root)] == ["a.txt"]


def test_this_chats_own_workspace_write_keeps_its_card_and_one_entry(place):
    from backend.workspace import identity

    root, ledger, ctx = place
    tracker = TurnFileChanges(str(root), ctx, ledger)
    token = identity.bind(ctx)
    try:
        runtime.get_writer().write_text("a.txt", "whole new\n", tool="workspace_write_file")
    finally:
        identity.reset(token)
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    [edit] = done(tracker, "mcp__uefn__workspace_write_file", {"path": "a.txt", "content": "whole new\n"}, "write")
    assert (edit["before"], edit["after"]) == (START, "whole new\n")
    assert len(entries(ledger, root)) == 1


def test_the_usual_order_is_as_before(place):
    root, ledger, ctx = place
    file = root / "a.txt"
    tracker = TurnFileChanges(str(root), ctx, ledger)
    done(tracker, "Read", {"file_path": str(file)}, "read")
    put(file, START.replace("two", "TWO"))
    [edit] = done(tracker, "Edit", swap(file, "two", "TWO"), "edit")
    assert edit["before"] == START
    assert done(tracker, "Read", {"file_path": str(file)}, "after") == []
    assert not tracker._passed and len(entries(ledger, root)) == 1


def test_windows_line_ends_in_the_file_match_the_edits_plain_ones(place):
    root, ledger, ctx = place
    file, crlf = root / "a.txt", START.replace("\n", "\r\n")
    put(file, crlf)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    put(file, crlf.replace("two\r\nthree", "2\r\n3"))
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    [edit] = done(tracker, "Edit", swap(file, "two\nthree", "2\n3"), "edit")
    assert (edit["before"], edit["after"]) == (crlf, crlf.replace("two\r\nthree", "2\r\n3"))


def test_what_is_kept_for_a_late_edit_has_a_limit(place, monkeypatch):
    from backend.agent.coding_agents import file_changes

    root, ledger, ctx = place
    monkeypatch.setattr(file_changes, "PASSED_MAX_CHARS", 50)
    for n in range(20):
        put(root / f"f{n}.txt", "x" * 20)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    for n in range(20):
        put(root / f"f{n}.txt", "y" * 20)
    done(tracker, "Read", {"file_path": "docs/1.md"}, "read")
    assert len(tracker._passed) == 2
