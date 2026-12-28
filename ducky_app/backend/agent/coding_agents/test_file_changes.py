"""Outside edits produce durable cards and real Changes/Revert entries."""
from pathlib import Path
import subprocess
import sys

import pytest

from backend.agent.coding_agents.file_changes import MAX_BYTES, TurnFileChanges
from backend.workspace import runtime
from backend.workspace.identity import RunContext
from backend.workspace.journal import FileChangeJournal
from backend.workspace.writer import ProjectWriter


def git(root, *args):
    return subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


def repo(root):
    root.mkdir()
    git(root, "init")
    git(root, "config", "user.name", "Test")
    git(root, "config", "user.email", "test@example.invalid")
    git(root, "config", "core.autocrlf", "false")
    (root / "file.txt").write_bytes(b"before\r\nkeep\r\n")
    (root / "dirty.txt").write_text("committed\n", encoding="utf-8")
    (root / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
    git(root, "add", ".")
    git(root, "commit", "-m", "initial")
    return root


@pytest.fixture
def env(tmp_path, monkeypatch):
    from backend.workspace import journal as journal_module
    monkeypatch.setattr(journal_module, "_use_db", lambda: False)
    root = repo(tmp_path / "repo")
    ledger = FileChangeJournal(lambda path: tmp_path / "ledger" / Path(path).name)
    ctx = RunContext(run_id="turn", conv_id="chat", coding_agent="codex")
    runtime.reset_for_tests(ProjectWriter.for_root(str(root), journal=ledger))
    yield root, ledger, ctx
    runtime.reset_for_tests(None)


def event(kind, name="file_change", args=None, id="call"):
    return {"type": kind, "tool": {"id": id, "name": name, "arguments": args or {}, "status": "success"}}


@pytest.mark.parametrize("tool,args", [
    ("file_change", {"paths": ["file.txt"], "path": "file.txt"}),
    ("command_execution", {"command": "a command that rewrites file.txt"}),
    ("Edit", {"file_path": "file.txt", "old_string": "before", "new_string": "after"}),
])
def test_edit_card_journal_and_exact_revert(env, tool, args):
    root, ledger, ctx = env
    # An existing dirty baseline must be preserved byte-for-byte, not HEAD.
    before = b"dirty before\r\nkeep\r\n"
    (root / "file.txt").write_bytes(before)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    tracker.process(event("tool", tool, args))
    if tool == "command_execution":
        subprocess.run([sys.executable, "-c",
                        "import pathlib,sys; pathlib.Path(sys.argv[1]).write_bytes(b'after\\r\\nkeep\\r\\n')",
                        str(root / "file.txt")], check=True)
    else:
        (root / "file.txt").write_bytes(b"after\r\nkeep\r\n")
    done = event("tool_done", tool, args)
    tracker.process(done)
    edit = done["tool"]["fileEdit"]
    assert done["tool"]["fileEdits"] == [edit]
    assert edit == {"path": "abs:" + (root / "file.txt").as_posix(),
                    "before": before.decode(), "after": "after\r\nkeep\r\n",
                    "linesAdded": 1, "linesRemoved": 1, "kind": "write"}
    blocks = [{"type": "tool_call", "id": "call", "name": tool}]
    tracker.enrich_blocks(blocks)
    assert blocks[0]["file_edits"] == [edit]
    tracker.close("done")
    run = ledger.get_run("turn", project_root=str(root))
    assert len(run["entries"]) == 1
    assert run["entries"][0]["tool"] == tool
    reverted = ledger.revert_entry("turn", 1, project_root=str(root))
    assert reverted["ok"], reverted
    assert (root / "file.txt").read_bytes() == before


def test_clean_head_baseline_and_multiple_edits_on_one_row(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    # Codex may supply a synthesized start only after the edit has landed.
    (root / "file.txt").write_text("new\n", encoding="utf-8")
    (root / "new file.txt").write_text("created\n", encoding="utf-8")
    args = {"paths": ["file.txt", "new file.txt"]}
    tracker.process(event("tool", args=args))
    done = event("tool_done", args=args)
    tracker.process(done)
    edits = done["tool"]["fileEdits"]
    assert len(edits) == 2
    assert edits[0]["before"] == "before\r\nkeep\r\n"
    assert edits[1]["kind"] == "create" and edits[1]["before"] == ""
    assert len(ledger.get_run("turn", project_root=str(root))["entries"]) == 2


def test_untouched_dirty_large_ignored_and_binary_skipped(env):
    root, ledger, ctx = env
    (root / "dirty.txt").write_text("existing user edits\n", encoding="utf-8")
    (root / "untracked.txt").write_text("existing untracked\n", encoding="utf-8")
    (root / "large.txt").write_bytes(b"x" * (MAX_BYTES + 1))
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "large.txt").write_text("shrunk\n", encoding="utf-8")
    (root / "ignored.txt").write_text("ignored\n", encoding="utf-8")
    (root / "binary.bin").write_bytes(b"\x00\xff")
    done = event("tool_done")
    done["tool"]["fileEdit"] = {"path": "large.txt"}  # Discard adapter guesses.
    tracker.process(done)
    assert "fileEdit" not in done["tool"]
    assert ledger.list_runs(project_root=str(root)) == []


def test_new_repo_named_by_shell_is_snapshotted_before_command(env, tmp_path):
    root, ledger, ctx = env
    other = repo(tmp_path / "another repo")
    (other / "file.txt").write_bytes(b"uncommitted before\n")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    args = {"command": f"git -C '{other}' status"}
    tracker.process(event("tool", "command_execution", args))
    (other / "file.txt").write_text("after\n", encoding="utf-8")
    done = event("tool_done", "command_execution", args)
    tracker.process(done)
    assert done["tool"]["fileEdit"]["before"] == "uncommitted before\n"
    assert ledger.get_run("turn", project_root=str(other))["entries"][0]["path"] == "file.txt"


def test_named_file_outside_git_has_before_and_revert(env, tmp_path):
    root, ledger, ctx = env
    outside = tmp_path / "outside"
    outside.mkdir()
    path = outside / "note.txt"
    path.write_bytes(b"before\r\n")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    args = {"file_path": str(path)}
    tracker.process(event("tool", "Edit", args))
    path.write_bytes(b"after\r\n")
    done = event("tool_done", "Edit", args)
    tracker.process(done)
    assert done["tool"]["fileEdit"]["before"] == "before\r\n"
    tracker.close("done")
    runtime.reset_for_tests(ProjectWriter.for_root(str(outside), journal=ledger))
    result = ledger.revert_entry("turn", 1, project_root=str(outside))
    assert result["ok"], result
    assert path.read_bytes() == b"before\r\n"


def test_shell_named_relative_file_outside_git(env, tmp_path):
    _, ledger, ctx = env
    outside = tmp_path / "plain"
    outside.mkdir()
    path = outside / "note.txt"
    path.write_bytes(b"before\n")
    tracker = TurnFileChanges(str(outside), ctx, ledger)
    args = {"command": "Set-Content note.txt 'after'"}
    tracker.process(event("tool", "command_execution", args))
    path.write_bytes(b"after\n")
    done = event("tool_done", "command_execution", args)
    tracker.process(done)
    assert done["tool"]["fileEdit"]["before"] == "before\n"


@pytest.mark.parametrize("before", [b"", b"delete me\r\n"])
def test_delete_and_revert_including_empty_file(env, before):
    root, ledger, ctx = env
    path = root / "file.txt"
    path.write_bytes(before)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    path.unlink()
    done = event("tool_done")
    tracker.process(done)
    assert done["tool"]["fileEdit"]["after"] == ""
    tracker.close("done")
    result = ledger.revert_entry("turn", 1, project_root=str(root))
    assert result["ok"], result
    assert path.read_bytes() == before


def test_repeat_tool_callbacks_do_not_duplicate_and_next_edit_uses_last_snapshot(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "file.txt").write_bytes(b"first\n")
    tracker.process(event("tool_done"))
    again = event("tool_done")
    tracker.process(again)
    assert "fileEdit" not in again["tool"]
    (root / "file.txt").write_text("second\n", encoding="utf-8")
    final = event("tool_done", id="next")
    tracker.process(final)
    assert final["tool"]["fileEdit"]["before"] == "first\n"
    assert len(ledger.get_run("turn", project_root=str(root))["entries"]) == 2


def test_mcp_project_writer_entry_is_not_duplicated(env):
    from backend.workspace import identity
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    token = identity.bind(ctx)
    try:
        runtime.get_writer().write_text("file.txt", "MCP edit\n", tool="workspace_write_file")
    finally:
        identity.reset(token)
    done = event("tool_done", "workspace_write_file", {"relative_path": "file.txt", "content": "MCP edit\n"})
    tracker.process(done)
    assert done["tool"]["fileEdit"]["after"] == "MCP edit\n"
    assert len(ledger.get_run("turn", project_root=str(root))["entries"]) == 1


def test_edit_and_commit_in_same_command_is_still_recorded(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "file.txt").write_text("committed edit\n", encoding="utf-8")
    git(root, "add", "file.txt")
    git(root, "commit", "-m", "edit")
    done = event("tool_done", "command_execution", {"command": "git commit -am edit"})
    tracker.process(done)
    assert done["tool"]["fileEdit"]["before"] == "before\r\nkeep\r\n"


def test_meaningful_change_ignores_line_endings_but_never_a_create_or_delete():
    from backend.agent.coding_agents.file_changes import Snapshot, is_meaningful_change

    assert not is_meaningful_change(Snapshot("a\r\nb\r\n", True), Snapshot("a\nb\n", True))
    assert not is_meaningful_change(Snapshot("a\n", True), Snapshot("a\n", True))
    assert is_meaningful_change(Snapshot("a\n", True), Snapshot("b\n", True))
    assert is_meaningful_change(Snapshot(), Snapshot("", True))  # an empty file made
    assert is_meaningful_change(Snapshot("", True), Snapshot())  # an empty file deleted


@pytest.mark.parametrize("command,expected", [
    ("git status", (False, False)),
    ("git commit -am edit", (False, False)),
    ("git checkout -- file.txt && git status", (True, True)),
    ("git -C 'C:/a b' --no-pager pull --rebase", (True, True)),
    ("cd repo; git.exe rebase origin/main 2>&1", (True, True)),
    ("git fetch origin && git rebase origin/main > /dev/null", (True, True)),
    ("git rebase origin/main && cargo test", (True, False)),
    ("git pull && echo hi > foo.txt", (True, False)),
    ("git stash > out.txt", (True, False)),
    ("echo 'git pull'", (False, False)),
    ("GIT_EDITOR=true env git -c core.x=1 merge main", (True, True)),
    ("bash -lc 'git checkout -- a.txt && git status'", (True, True)),
    ("pwsh -Command 'git pull; Set-Content x.txt 1'", (True, False)),
    ("bash -c 'echo hi' && git pull", (True, True)),
    ("(cd sub && C:\\Git\\bin\\git.exe --git-dir=.git reset --hard) >nul", (True, True)),
    ("git pull | tee log.txt", (True, False)),
    ("git pull \\> x", (True, True)),
])
def test_shell_vcs_classifier(command, expected):
    from backend.agent.coding_agents.file_changes import classify_shell_vcs

    assert classify_shell_vcs(command) == expected


def _foreign_commits(root, count=3):
    """Commits someone else pushed: on a side branch the current one is rebased onto."""
    here = git(root, "rev-parse", "--abbrev-ref", "HEAD").stdout.decode().strip()
    git(root, "checkout", "-q", "-B", "upstream")
    for n in range(count):
        (root / f"foreign{n}.txt").write_text(f"theirs {n}\n", encoding="utf-8")
        git(root, "add", f"foreign{n}.txt")
        git(root, "commit", "-q", "-m", f"foreign {n}")
    git(root, "checkout", "-q", here)


def _head(root):
    return git(root, "rev-parse", "HEAD").stdout.decode().strip()


def test_a_line_ending_flip_is_no_edit_and_the_next_edit_diffs_from_it(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "file.txt").write_bytes(b"before\nkeep\n")
    build = event("tool_done", "command_execution", {"command": "npm run build"}, id="build")
    tracker.process(build)
    assert build["tool"]["fileEdits"] == [] and "fileEdit" not in build["tool"]
    assert ledger.list_runs(project_root=str(root)) == []
    (root / "file.txt").write_bytes(b"after\nkeep\n")
    edit = event("tool_done", "command_execution", {"command": "npm run gen"}, id="gen")
    tracker.process(edit)
    assert edit["tool"]["fileEdit"]["before"] == "before\nkeep\n"
    assert (edit["tool"]["fileEdit"]["linesAdded"], edit["tool"]["fileEdit"]["linesRemoved"]) == (1, 1)


def test_git_checkout_discarding_edits_is_no_edit(env):
    root, ledger, ctx = env
    (root / "file.txt").write_text("someone's dirty edit\n", encoding="utf-8")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    git(root, "checkout", "--", "file.txt")
    done = event("tool_done", "command_execution", {"command": "git checkout -- file.txt && git status"})
    tracker.process(done)
    assert done["tool"]["fileEdits"] == []
    assert ledger.list_runs(project_root=str(root)) == []


def test_a_rebase_over_foreign_commits_is_absorbed(env):
    root, ledger, ctx = env
    _foreign_commits(root)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    git(root, "rebase", "-q", "upstream")
    done = event("tool_done", "command_execution", {"command": "git fetch origin && git rebase origin/main"})
    tracker.process(done)
    assert done["tool"]["fileEdits"] == []
    assert ledger.list_runs(project_root=str(root)) == []
    assert next(iter(tracker.repos.values())).head == _head(root)
    status = event("tool_done", "command_execution", {"command": "git status"}, id="status")
    tracker.process(status)
    assert status["tool"]["fileEdits"] == []


def test_a_rebase_chained_with_a_write_keeps_only_the_write(env):
    root, ledger, ctx = env
    _foreign_commits(root)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    git(root, "rebase", "-q", "upstream")
    (root / "real.txt").write_text("hi\n", encoding="utf-8")
    done = event("tool_done", "command_execution", {"command": "git rebase upstream && echo hi > real.txt"})
    tracker.process(done)
    assert [Path(e["path"][4:]).name for e in done["tool"]["fileEdits"]] == ["real.txt"]
    assert done["tool"]["fileEdit"]["kind"] == "create"
    assert [e["path"] for e in ledger.get_run("turn", project_root=str(root))["entries"]] == ["real.txt"]
    assert next(iter(tracker.repos.values())).head == _head(root)


def test_an_edit_then_its_commit_is_one_edit_and_head_moves(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "file.txt").write_text("edited\n", encoding="utf-8")
    edit = event("tool_done", "Edit", {"file_path": "file.txt"}, id="edit")
    tracker.process(edit)
    assert len(edit["tool"]["fileEdits"]) == 1
    git(root, "commit", "-q", "-am", "edit")
    commit = event("tool_done", "command_execution", {"command": "git commit -am edit"}, id="commit")
    tracker.process(commit)
    assert commit["tool"]["fileEdits"] == []
    assert next(iter(tracker.repos.values())).head == _head(root)
    assert len(ledger.get_run("turn", project_root=str(root))["entries"]) == 1


def test_a_shell_redirect_write_is_still_an_edit(env):
    root, ledger, ctx = env
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "foo.txt").write_text("hi\n", encoding="utf-8")
    done = event("tool_done", "command_execution", {"command": "echo hi > foo.txt"})
    tracker.process(done)
    assert [Path(e["path"][4:]).name for e in done["tool"]["fileEdits"]] == ["foo.txt"]
    assert [e["path"] for e in ledger.get_run("turn", project_root=str(root))["entries"]] == ["foo.txt"]


def test_checkpoint_receives_enriched_cards_before_persisting(env, monkeypatch):
    from backend.agent.coding_agents import runner
    from types import SimpleNamespace
    root, ledger, ctx = env
    monkeypatch.setattr(runner, "checkpoint_coding_turn", lambda *a, **kw: None)
    checkpoint = runner._TurnCheckpoint(SimpleNamespace(id="chat"), "codex", "turn")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    events = []
    push = tracker.wrap(checkpoint.wrap(events.append))
    push(event("tool"))
    (root / "file.txt").write_text("after\n", encoding="utf-8")
    push(event("tool_done"))
    assert checkpoint.blocks[0]["file_edits"] == events[-1]["tool"]["fileEdits"]
    assert checkpoint.blocks[0]["file_edit"]["before"] == "before\r\nkeep\r\n"


def test_runner_launch_wires_snapshots_live_and_into_final_blocks(env, monkeypatch):
    from types import SimpleNamespace
    from backend.agent.coding_agents import runner, readiness, mcp_inject
    from backend.agent.coding_agents.base import CodingAgentLaunchResult
    from frontend.ui_web import workspace_bootstrap, live_agent_runs
    from backend.bridge import status
    from backend.uefn_plugins.plugin_host.testing import patch_host

    root, ledger, ctx = env
    seen = []

    def launch(**kwargs):
        kwargs["push"](event("tool", "command_execution"))
        (root / "file.txt").write_bytes(b"native edit\r\n")
        kwargs["push"](event("tool_done", "command_execution", {"command": "rewrite file.txt"}))
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", blocks=[{
            "type": "tool_call", "id": "call", "name": "command_execution", "status": "success",
        }])

    adapter = SimpleNamespace(label="Test CLI", detect=lambda _: SimpleNamespace(available=True),
                              capabilities=SimpleNamespace(resume=False), launch=launch)
    monkeypatch.setattr(runner, "normalize_coding_agent", lambda _: "codex")
    monkeypatch.setattr(runner, "get_adapter", lambda _: adapter)
    monkeypatch.setattr(runner, "coding_mode_launch_kwargs", lambda *a: {})
    monkeypatch.setattr(runner.PanelSettings, "load", lambda: SimpleNamespace(uefn_project_root=str(root)))
    monkeypatch.setattr(runner, "apply_workspace_env", lambda *a: None)
    monkeypatch.setattr(runner, "coding_agent_cfg", lambda *a: {})
    monkeypatch.setattr(runner, "bootstrap_system_prompt", lambda **kw: "")
    monkeypatch.setattr(runner, "write_uefn_mcp_config", lambda **kw: root / "unused-mcp")
    monkeypatch.setattr(runner, "write_prompt_file", lambda *a, **kw: root / "unused-prompt")
    monkeypatch.setattr(runner, "launch_env", lambda **kw: {})
    monkeypatch.setattr(runner, "_normalize_launch_model", lambda *a: "model")
    monkeypatch.setattr(runner, "record_coding_agent_usage", lambda *a, **kw: None)
    monkeypatch.setattr(runner, "checkpoint_coding_turn", lambda *a, **kw: None)
    monkeypatch.setattr(runner, "_emit_assistant", lambda *a, **kw: kw)
    monkeypatch.setattr(status, "fetch_listener_status", lambda *a, **kw: {})
    patch_host(monkeypatch, "get_coding_agent_registration", lambda *a: {})
    monkeypatch.setattr(mcp_inject, "deployed_skill_packs", lambda *a: ("", []))
    monkeypatch.setattr(workspace_bootstrap, "build_run_context", lambda *a, **kw: ctx)
    monkeypatch.setattr(workspace_bootstrap, "build_journal", lambda: ledger)
    monkeypatch.setattr(workspace_bootstrap, "record_external_edits", lambda *a: [])
    monkeypatch.setattr(live_agent_runs, "set_live_writer", lambda *a: None)
    monkeypatch.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: adapter.launch(**kw))
    conv = SimpleNamespace(id="chat", coding_agent="codex", messages=[], ducky_name="", ducky_personality="",
                           coding_agent_stats={}, model="model")
    result = runner._run_coding_agent_message(conv, "edit", model="model", push=seen.append, run_id="turn")
    live = next(row["tool"]["fileEdits"] for row in seen if row["type"] == "tool_done")
    assert live[0]["before"] == "before\r\nkeep\r\n"
    assert result["blocks"][0]["file_edits"] == live
    assert ledger.get_run("turn", project_root=str(root))["status"] == "done"


def plain_project(tmp_path):
    """A UEFN island folder: not a git repo, binary assets beside text files."""
    root = tmp_path / "Island"
    (root / "Content" / "Verse").mkdir(parents=True)
    (root / "Content" / "Verse" / "game.verse").write_bytes(b"before\r\n")
    (root / "Content" / "Hero.uasset").write_bytes(b"\x00binary")
    (root / ".ducky").mkdir()
    (root / ".ducky" / "plan.json").write_text("{}", encoding="utf-8")
    return root


def test_codex_edit_reported_after_it_landed_in_a_folder_outside_git(env, tmp_path):
    # Live 1.2.363 test: Codex created release_probe.txt in an island folder; its
    # file_change arrived after the edit, so there was no card and no Changes entry.
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "Content" / "Verse" / "game.verse").write_bytes(b"after\r\n")
    (root / "release_probe.txt").write_text("probe\n", encoding="utf-8")
    args = {"paths": [str(root / "Content" / "Verse" / "game.verse"), str(root / "release_probe.txt")]}
    tracker.process(event("tool", args=args))
    done = event("tool_done", args=args)
    tracker.process(done)
    edits = {Path(edit["path"][4:]).name: edit for edit in done["tool"]["fileEdits"]}
    assert edits["game.verse"]["before"] == "before\r\n" and edits["game.verse"]["after"] == "after\r\n"
    assert edits["release_probe.txt"]["kind"] == "create" and edits["release_probe.txt"]["before"] == ""
    tracker.close("done")
    run = ledger.get_run("turn", project_root=str(root))
    assert len(run["entries"]) == 2
    runtime.reset_for_tests(ProjectWriter.for_root(str(root), journal=ledger))
    seq = next(entry["seq"] for entry in run["entries"] if entry["path"].endswith("game.verse"))
    assert ledger.revert_entry("turn", seq, project_root=str(root))["ok"]
    assert (root / "Content" / "Verse" / "game.verse").read_bytes() == b"before\r\n"


def test_a_shell_edit_that_names_no_file_is_still_caught_outside_git(env, tmp_path):
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    args = {"command": "python -m tools.regenerate"}
    tracker.process(event("tool", "command_execution", args))
    (root / "Content" / "Verse" / "game.verse").write_bytes(b"generated\r\n")
    done = event("tool_done", "command_execution", args)
    tracker.process(done)
    assert [Path(edit["path"][4:]).name for edit in done["tool"]["fileEdits"]] == ["game.verse"]
    assert done["tool"]["fileEdit"]["before"] == "before\r\n"


def test_binary_assets_and_ducky_or_build_folders_are_not_edits(env, tmp_path):
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "Content" / "Hero.uasset").write_bytes(b"\x00changed")
    (root / ".ducky" / "plan.json").write_text('{"x": 1}', encoding="utf-8")
    (root / "Saved").mkdir()
    (root / "Saved" / "log.txt").write_text("log\n", encoding="utf-8")
    done = event("tool_done", "command_execution", {"command": "noop"})
    tracker.process(done)
    assert done["tool"]["fileEdits"] == []
    assert ledger.list_runs(project_root=str(root)) == []


def test_hidden_folders_like_lore_are_never_walked(env, tmp_path):
    # Oct 21 2026: an island's .lore/mutable (Lore's store, ~20,000 binary files) filled the
    # file cap, and every Codex turn opened each of them: 13 s before launch.
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    (root / ".lore" / "mutable").mkdir(parents=True)
    (root / ".lore" / "mutable" / "a1b2c3").write_bytes(b"\x00lore object")
    (root / ".lore" / "notes.txt").write_text("text, still hidden\n", encoding="utf-8")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    assert set(tracker.folders[root.resolve()].stats) == {"Content/Verse/game.verse"}


def test_the_whole_profile_or_a_drive_is_never_snapshotted():
    from backend.agent.coding_agents.file_changes import _folder_worth_snapshotting

    assert not _folder_worth_snapshotting(Path.home().resolve())
    assert not _folder_worth_snapshotting(Path(Path.home().anchor))


def test_two_agents_in_one_folder_each_get_only_their_own_file(env, tmp_path):
    # Oct 10 2026 team test: Writer A's turn showed Writer B's new file under a
    # find_workflows call, and B's showed A's under a plan tick. Reverting A's turn
    # would have deleted B's file.
    from backend.workspace.identity import RunContext

    _, ledger, ctx = env
    root = plain_project(tmp_path)
    a = TurnFileChanges(str(root), ctx, ledger)
    b = TurnFileChanges(str(root), RunContext(run_id="turn-b", conv_id="chat-b", coding_agent="codex"), ledger)
    a_file, b_file = root / "Content" / "team_a.txt", root / "Content" / "team_b.txt"
    b_file.write_text("beta\n", encoding="utf-8")  # B's apply_patch lands first
    read = event("tool_done", "uefn/find_workflows", {"task": "write team_a"}, id="a-read")
    a.process(read)
    assert read["tool"]["fileEdits"] == []
    a_file.write_text("alpha\n", encoding="utf-8")
    a_patch = event("tool_done", "file_change", {"paths": [str(a_file)], "path": str(a_file)}, id="a-patch")
    a.process(a_patch)
    b_patch = event("tool_done", "file_change", {"paths": [str(b_file)], "path": str(b_file)}, id="b-patch")
    b.process(b_patch)
    tick = event("tool_done", "uefn/ducky_plan_update_node", {"node_id": "b1", "status": "completed"}, id="b-tick")
    b.process(tick)
    assert [Path(e["path"][4:]).name for e in a_patch["tool"]["fileEdits"]] == ["team_a.txt"]
    assert [Path(e["path"][4:]).name for e in b_patch["tool"]["fileEdits"]] == ["team_b.txt"]
    assert tick["tool"]["fileEdits"] == []
    paths = {e["path"] for e in ledger.get_run("turn", project_root=str(root))["entries"]}
    assert paths == {"Content/team_a.txt"}


def test_turns_in_one_folder_hold_each_files_text_once(env, tmp_path):
    # Dec 27 2026: 12 agents in a project of 36 MB outside git held 420 MB of the same text.
    import gc

    from backend.agent.coding_agents import file_changes

    _, ledger, ctx = env
    root = plain_project(tmp_path)
    game, name = root / "Content" / "Verse" / "game.verse", "Content/Verse/game.verse"
    a = TurnFileChanges(str(root), ctx, ledger)
    b = TurnFileChanges(str(root), RunContext(run_id="turn-b", conv_id="chat-b", coding_agent="codex"), ledger)

    def held(turn):
        return turn.folders[root.resolve()].texts[name]

    assert held(a) is held(b)
    game.write_bytes(b"after\r\n")
    edit = event("tool_done", args={"path": str(game)}, id="a-edit")
    a.process(edit)
    assert (held(a).text, held(b).text) == ("after\r\n", "before\r\n")  # B has not looked yet
    look = event("tool_done", "command_execution", {"command": "noop"}, id="b-look")
    b.process(look)
    assert edit["tool"]["fileEdit"]["before"] == "before\r\n" and look["tool"]["fileEdits"] == []
    assert held(a) is held(b)
    path = str(root.resolve() / name)
    assert path in file_changes._held
    del a, b
    gc.collect()
    assert path not in file_changes._held


def test_a_listed_folder_claims_nothing_and_a_shell_command_claims_what_it_wrote(env, tmp_path):
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    tracker = TurnFileChanges(str(root), ctx, ledger)
    (root / "Content" / "other.txt").write_text("someone else\n", encoding="utf-8")
    listing = event("tool_done", "uefn/workspace_list_dir", {"path": "Content", "cwd": str(root)}, id="ls")
    tracker.process(listing)
    assert listing["tool"]["fileEdits"] == []
    (root / "Content" / "Verse" / "game.verse").write_bytes(b"built\r\n")
    build = event("tool_done", "command_execution", {"command": "python build.py"}, id="build")
    tracker.process(build)
    assert [Path(e["path"][4:]).name for e in build["tool"]["fileEdits"]] == ["game.verse"]


def test_a_long_shell_call_does_not_claim_another_chats_journaled_write(env, tmp_path):
    # Nov 2 2026: chat A's 9-minute terminal run showed chat B's .verse edits as its own.
    _, ledger, ctx = env
    root = plain_project(tmp_path)
    a = TurnFileChanges(str(root), ctx, ledger)
    b = TurnFileChanges(str(root), RunContext(run_id="turn-b", conv_id="chat-b", coding_agent="codex"), ledger)
    game = root / "Content" / "Verse" / "game.verse"
    game.write_text("chat b\n", encoding="utf-8")
    b_edit = event("tool_done", "Edit", {"file_path": str(game)}, id="b-edit")
    b.process(b_edit)
    assert [Path(e["path"][4:]).name for e in b_edit["tool"]["fileEdits"]] == ["game.verse"]
    run = event("tool_done", "uefn/ducky_terminal_run", {"command": "pytest", "session_id": "s"}, id="a-run")
    a.process(run)
    assert run["tool"]["fileEdits"] == []


def test_an_edit_tool_tells_team_folders_before_and_after_it_runs(env, monkeypatch):
    """A plugin's shared folder hears which files an outside AI edits, so the team sync
    sends them as that AI's change. A read names files too and tells nothing."""
    from backend.uefn_plugins import team_folders

    root, ledger, _ = env
    heard = []
    monkeypatch.setattr(team_folders, "note_ai_edit", lambda paths, ducky="": heard.append(([str(p) for p in paths], ducky)))
    ctx = RunContext(run_id="turn", conv_id="chat", coding_agent="claude", ducky_name="Builder")
    tracker = TurnFileChanges(str(root), ctx, ledger)
    tracker.process(event("tool", "Read", {"file_path": "file.txt"}))
    assert heard == []
    tracker.process(event("tool", "Edit", {"file_path": "file.txt", "old_string": "before", "new_string": "after"}))
    (root / "file.txt").write_bytes(b"after\r\nkeep\r\n")
    tracker.process(event("tool_done", "Edit", {"file_path": "file.txt", "old_string": "before", "new_string": "after"}))
    target = str((root / "file.txt").resolve())
    assert [(paths, ducky) for paths, ducky in heard] == [([str(root / "file.txt")], "Builder"), ([target], "Builder")]


def test_a_sandbox_worktrees_edit_goes_in_its_repos_ledger_and_scratch_in_none(env, tmp_path, monkeypatch):
    """A worktree in a chat's sandbox is listed with the repo it copies, marked a copy: it
    moves no stamp of the repo's file and never reverts. Any other sandbox folder is scratch."""
    from backend.sandbox import paths
    from backend.workspace.journal import SANDBOX_COPY

    root, ledger, ctx = env
    monkeypatch.setattr(paths, "root", lambda: tmp_path / "sandboxes")
    work = tmp_path / "sandboxes" / "chat" / "work"
    (work / "notes").mkdir(parents=True)
    copy = work / "copy"
    git(root, "worktree", "add", "--detach", str(copy))
    tracker = TurnFileChanges(str(copy), ctx, ledger)
    args = {"paths": [str(copy / "file.txt"), str(work / "notes" / "n.txt")]}
    tracker.process(event("tool", args=args))
    (copy / "file.txt").write_text("in the copy\n", encoding="utf-8")
    (work / "notes" / "n.txt").write_text("scratch\n", encoding="utf-8")
    done = event("tool_done", args=args)
    tracker.process(done)
    tracker.close("done")
    assert len(done["tool"]["fileEdits"]) == 2  # the chat still shows both
    run = ledger.get_run("turn", project_root=str(root))
    assert run["status"] == "done"
    assert [(e["path"], e["sandbox"], Path(e["abs_path"])) for e in run["entries"]] == [("file.txt", True, (copy / "file.txt").resolve())]
    assert ledger.index_stamp("file.txt", project_root=str(root)) is None
    assert ledger.revert_entry("turn", 1, project_root=str(root))["errors"] == [SANDBOX_COPY]
    assert ledger.revert_run("turn", project_root=str(root))["reverted"] == []
    assert (root / "file.txt").read_bytes() == b"before\r\nkeep\r\n"
    for folder in (copy, work / "notes"):
        assert ledger.list_runs(project_root=str(folder), limit=50, archived=None) == []


def test_the_ledger_lists_every_projects_runs_and_reverts_only_the_open_ones(env, tmp_path):
    root, ledger, _ = env
    other = repo(tmp_path / "other")
    for where, run_id in ((root, "here"), (other, "there")):
        tracker = TurnFileChanges(str(where), RunContext(run_id=run_id, conv_id="chat", coding_agent="codex"), ledger)
        tracker.process(event("tool", args={"paths": ["file.txt"]}))
        (where / "file.txt").write_text(f"{run_id}\n", encoding="utf-8")
        tracker.process(event("tool_done", args={"paths": ["file.txt"]}))
        tracker.close("done")
    listed = ledger.list_all_runs(project_root=str(root), limit=50)
    assert sorted((r["run_id"], r["project_name"], r["open_project"]) for r in listed) == [
        ("here", "repo", True), ("there", "other", False)]
    assert ledger.find_run("there", project_root=str(root))["entries"][0]["path"] == "file.txt"
    with pytest.raises(ValueError, match="not found"):
        ledger.revert_run("there", project_root=str(root))  # the writer only reaches the open project
    assert ledger.set_archived_everywhere(project_root=str(root), conv_id="chat") == {"updated": 2}
    assert ledger.list_all_runs(project_root=str(root), limit=50) == []
    assert ledger.delete_runs_everywhere(project_root=str(root), archived_only=True)["removed_runs"] == 2
