"""Core tools on both backends: the same call gives the same ``CallToolResult``.

Python runs the tool the way its MCP server does past the gates (``FastMCP.call_tool``),
Rust answers ``/__rs/tools/call/<name>``. Both see one temp project and one temp app
data folder; nothing reaches the person's own projects or a running UEFN.
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import threading
import time
from pathlib import Path
from typing import Any

import pytest



def contract() -> dict:
    """``backend/tools/tool_contract.json``: the tools' names, descriptions and schemas."""
    path = Path(__file__).resolve().parents[2] / "backend" / "tools" / "tool_contract.json"
    return json.loads(path.read_text(encoding="utf-8"))

RUST_TOOLS = ("workspace_read_file", "workspace_read_files", "workspace_git", "workspace_list_dir", "workspace_file_outline",
              "workspace_search", "workspace_find", "workspace_tree", "workspace_write_file", "workspace_edit_file",
              "workspace_multi_edit", "workspace_replace_lines", "changeset_list", "changeset_contents", "changeset_archive",
              "uefn_editor_python_hints", "ping", "get_log", "get_editor_log",
              "ducky_health", "ducky_self_care", "uefn_window_list", "uefn_wait_window",
              "code_detect_project", "code_list_errors", "code_open_file", "ducky_token_audit")


@pytest.fixture
def project(tmp_path: Path, monkeypatch, rust_store) -> Path:
    root = tmp_path / "proj"
    (root / "src").mkdir(parents=True)
    (root / "src" / "a.py").write_bytes(b"first\r\nsecond\r\nthird\r\n")
    (root / "src" / "b.txt").write_text("".join(f"line {n}\n" for n in range(1, 2011)), encoding="utf-8")
    (root / "notes.md").write_text("# Title\n\nbody é\n", encoding="utf-8")
    (root / ".env").write_text("SECRET=1\n", encoding="utf-8")
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(root))
    monkeypatch.delenv("UEFN_VSCODE_WORKSPACE_FOLDERS", raising=False)
    return root


def python_call(name: str, args: dict[str, Any]) -> dict[str, Any]:
    import backend.tools  # noqa: F401 - registers the core tools
    from mcp.server.fastmcp import FastMCP
    from mcp.server.fastmcp.exceptions import ToolError

    from backend.server import mcp

    try:
        blocks = asyncio.run(FastMCP.call_tool(mcp, name, args))
    except ToolError as exc:  # the low-level server sends it as an error result
        return {"content": [{"type": "text", "text": str(exc)}], "isError": True}
    if isinstance(blocks, tuple):
        blocks = blocks[0]
    return {"content": [b.model_dump(mode="json", exclude_none=True) for b in blocks], "isError": False}


def rust_call(rust: Any, root: Path, name: str, args: dict[str, Any]) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(root)}})
    assert status == 200, reply
    return reply


def same(rust: Any, root: Path, name: str, args: dict[str, Any]) -> dict[str, Any]:
    theirs = python_call(name, args)
    ours = rust_call(rust, root, name, args)
    assert ours == theirs, f"{name}({args}):\nrust   {json.dumps(ours)[:2000]}\npython {json.dumps(theirs)[:2000]}"
    return theirs


def first_text(result: dict[str, Any]) -> str:
    return result["content"][0]["text"]


def same_refusal(ours: dict[str, Any], theirs: dict[str, Any], name: str, field: str) -> None:
    """An argument pydantic refuses: both are errors of this tool naming the field (pydantic's own
    wording carries its version and docs URL, which Rust does not copy)."""
    for reply in (ours, theirs):
        assert reply["isError"] is True, reply
        assert first_text(reply).startswith(f"Error executing tool {name}: "), reply
        assert field in first_text(reply), reply


def test_rust_lists_its_tools_with_the_contract_schemas(rust_store) -> None:
    status, reply = rust_store.request("/__rs/tools/list")
    assert status == 200
    rows = {row["name"]: row for row in reply["tools"]}
    assert set(RUST_TOOLS) <= set(rows)
    for name, row in rows.items():
        assert row["description"] == contract()[name]["description"], name
        assert row["inputSchema"] == contract()[name]["input"]


@pytest.mark.parametrize("args", [
    {"relative_path": "src/a.py"},
    {"path": "src/a.py", "start_line": 2, "end_line": 3, "line_numbers": True},
    {"relative_path": "src/b.txt"},
    {"relative_path": "src/b.txt", "start_line": 2001},
    {"relative_path": "notes.md", "format": "json"},
    {"relative_path": "notes.md", "format": "json", "pretty": True},
    {"relative_path": "src", "path": "a.py"},
    {"relative_path": "src/missing.py"},
    {"relative_path": "../outside.txt"},
    {"relative_path": ".env"},
    {},
], ids=lambda args: json.dumps(args))
def test_workspace_read_file(project, rust_store, args) -> None:
    result = same(rust_store, project, "workspace_read_file", args)
    if args.get("relative_path") == "src/a.py" and len(args) == 1:
        assert first_text(result) == "src/a.py  lines 1-3 of 3\nfirst\nsecond\nthird\n"


def test_workspace_read_file_of_a_chat_attachment(project, rust_store, tmp_path) -> None:
    attached = tmp_path / "UEFN-Ducky" / "chats" / "c1" / "attachments" / "note.txt"
    attached.parent.mkdir(parents=True)
    attached.write_text("from the chat\n", encoding="utf-8")
    same(rust_store, project, "workspace_read_file", {"path": str(attached)})


@pytest.mark.parametrize("args", [
    {"paths": ["src/a.py", "notes.md", "src/missing.py"]},
    {"paths": ["src/a.py", "notes.md"], "start_line": 1, "end_line": 1, "format": "json"},
    {"paths": [f"src/{n}.py" for n in range(22)]},
    {"paths": ["src/b.txt"] * 20},  # over 30,000 characters: both spill
    {"paths": []},
], ids=lambda args: json.dumps(args)[:60])
def test_workspace_read_files(project, rust_store, args) -> None:
    theirs = python_call("workspace_read_files", args)
    ours = rust_call(rust_store, project, "workspace_read_files", args)
    if theirs["content"] and first_text(theirs).startswith('{"truncated": true'):
        # The spill file's name and path carry the time and a random id.
        ignore = ("path", "name")
        strip = lambda r: {k: v for k, v in json.loads(first_text(r)).items() if k not in ignore}  # noqa: E731
        assert strip(ours) == strip(theirs)
        assert Path(json.loads(first_text(ours))["path"]).read_text(encoding="utf-8") == \
            Path(json.loads(first_text(theirs))["path"]).read_text(encoding="utf-8")
        return
    assert ours == theirs


@pytest.mark.parametrize("args", [
    {},
    {"relative_path": "src"},
    {"path": "src"},
    {"relative_path": "not/yet"},
    {"relative_path": "src/a.py"},
    {"relative_path": "..", "pretty": True},
], ids=lambda args: json.dumps(args))
def test_workspace_list_dir(project, rust_store, args) -> None:
    (project / "Saved").mkdir()
    (project / "Map.umap").write_bytes(b"\0")
    same(rust_store, project, "workspace_list_dir", args)


OUTLINED = {
    "src/m.py": "class A:\n    def f(self):\n        pass\n\n\ndef g():\n    return 1\n",
    "src/m.ts": "export class Box {\n  open(): void {\n    if (x) {\n    }\n  }\n}\nexport const run = async () => 1;\n",
    "src/m.rs": "pub struct S;\nimpl S {\n    pub fn new() -> Self { S }\n}\nmod tests {}\n",
    "src/m.verse": "my_device := class(creative_device):\n    OnBegin<override>()<suspends>:void=\n        Print(\"hi\")\n",
    "src/m.md": "# Title\n\n## Part ##\ntext\n",
    "src/m.go": "func main() {}\ntype T struct{}\n",
    "src/m.txt": "plain\n",
    "src/bin.py": "x = 1\0\n",
}


@pytest.mark.parametrize("name", sorted(OUTLINED) + ["src/missing.py"])
def test_workspace_file_outline(project, rust_store, name) -> None:
    for rel, text in OUTLINED.items():
        (project / rel).write_text(text, encoding="utf-8", newline="")
    same(rust_store, project, "workspace_file_outline", {"path": name})


@pytest.fixture
def repo(project) -> Path:
    if shutil.which("git") is None:
        pytest.skip("git is not installed")
    env = {"GIT_AUTHOR_NAME": "T", "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "T",
           "GIT_COMMITTER_EMAIL": "t@example.invalid", "GIT_AUTHOR_DATE": "2026-01-01T00:00:00Z",
           "GIT_COMMITTER_DATE": "2026-01-01T00:00:00Z"}
    run = lambda *argv: subprocess.run(["git", *argv], cwd=project, check=True, capture_output=True, env={**os.environ, **env})  # noqa: E731
    run("init", "-q", "-b", "main")
    run("add", "src/a.py", "notes.md")
    run("commit", "-q", "-m", "first")
    (project / "notes.md").write_text("changed\n", encoding="utf-8")
    return project


@pytest.mark.parametrize("args", [
    {"command": "status", "args": ["--short"]},
    {"command": "log", "args": ["--format=%s %an"]},
    {"command": "diff", "format": "json"},
    {"command": "show", "args": ["no-such-rev"]},
    {"command": "branch", "args": ["--show-current"]},
    {"command": "branch", "args": ["new-one"]},
    {"command": "commit", "args": ["-m", "x"]},
    {"command": "diff", "args": ["--output=x.txt"]},
    {"command": "ls-files", "path": "src"},
    {"command": "ls-files", "path": "src/a.py"},
    {"command": "status", "path": "../elsewhere"},
], ids=lambda args: json.dumps(args))
def test_workspace_git(repo, rust_store, args) -> None:
    same(rust_store, repo, "workspace_git", args)


def _search_tree(root: Path) -> None:
    (root / "src" / "deep").mkdir()
    (root / "src" / "deep" / "c.py").write_text("def second():\n    return 'Second'\n", encoding="utf-8")
    (root / "src" / "img.png").write_bytes(b"second\0")
    (root / "node_modules").mkdir()
    (root / "node_modules" / "x.js").write_text("second\n", encoding="utf-8")
    (root / "ignored").mkdir()
    (root / "ignored" / "y.txt").write_text("second\n", encoding="utf-8")
    (root / ".gitignore").write_text("ignored/\n", encoding="utf-8")


SEARCHES = [
    {"pattern": "second"},
    {"pattern": "second", "case_sensitive": True},
    {"pattern": "sec.nd", "regex": True, "context": 1},
    {"pattern": "^second$", "regex": True},
    {"pattern": "second", "glob": "*.py", "output_mode": "files"},
    {"pattern": "second", "glob": "src/**/*.py", "output_mode": "count"},
    {"pattern": "line 20", "path": "src/b.txt", "max_results": 3},
    {"pattern": "second", "format": "json", "context": 1},
    {"pattern": "second", "path": "src", "output_mode": "files", "format": "json", "pretty": True},
    {"pattern": " "},
    {"pattern": "x", "output_mode": "lines"},
    {"pattern": "SECRET", "path": ".env"},
    {"pattern": "second", "path": "src/gone.py"},
    {"pattern": "second", "path": "src/img.png", "format": "json"},
]
FINDS = [
    {},
    {"pattern": "*.py"},
    {"pattern": "src/**/*.py", "pretty": True},
    {"pattern": "deep"},
    {"pattern": "*", "max_results": 2},
    {"pattern": "*.py", "path": "src/deep"},
    {"pattern": "*.py", "path": "src/gone"},
]
TREES = [{}, {"depth": 1}, {"path": "src", "depth": 2, "pretty": True}, {"max_entries": 10}, {"path": "notes.md"}]


@pytest.mark.parametrize("args", SEARCHES, ids=lambda args: json.dumps(args))
def test_workspace_search_walking_the_folder(project, rust_store, args) -> None:
    _search_tree(project)
    same(rust_store, project, "workspace_search", args)


@pytest.mark.parametrize("args", SEARCHES, ids=lambda args: json.dumps(args))
def test_workspace_search_with_git_grep(repo, rust_store, args) -> None:
    _search_tree(repo)
    same(rust_store, repo, "workspace_search", args)


def test_workspace_search_refuses_a_broken_regex(project, rust_store) -> None:
    # The regex engines word the reason differently; both refuse it the same way.
    args = {"pattern": "(", "regex": True}
    theirs, ours = python_call("workspace_search", args), rust_call(rust_store, project, "workspace_search", args)
    assert theirs["isError"] and ours["isError"]
    assert first_text(ours).startswith("Error executing tool workspace_search: Not a valid regular expression: ")


@pytest.mark.parametrize("args", FINDS, ids=lambda args: json.dumps(args))
def test_workspace_find_walking_the_folder(project, rust_store, args) -> None:
    _search_tree(project)
    same(rust_store, project, "workspace_find", args)


@pytest.mark.parametrize("args", FINDS, ids=lambda args: json.dumps(args))
def test_workspace_find_with_git_ls_files(repo, rust_store, args) -> None:
    _search_tree(repo)
    same(rust_store, repo, "workspace_find", args)


@pytest.mark.parametrize("args", TREES, ids=lambda args: json.dumps(args))
def test_workspace_tree(project, rust_store, args) -> None:
    _search_tree(project)
    same(rust_store, project, "workspace_tree", args)


WRITES = [
    ("workspace_write_file", {"relative_path": "new/w.txt", "content": "hi\n"}),
    ("workspace_write_file", {"path": "notes.md", "content": "# Title\n\nbody é\nmore\n", "pretty": True}),
    ("workspace_write_file", {"relative_path": "../out.txt", "content": "x"}),
    ("workspace_write_file", {"relative_path": ".env", "content": "x"}),
    ("workspace_write_file", {"content": "x"}),
    ("workspace_write_file", {"relative_path": "big.txt", "content": "".join(f"row {n}\n" for n in range(3000)).replace("row 7\n", "row seven\n")}),
    ("workspace_edit_file", {"relative_path": "src/a.py", "old_text": "second", "new_text": "2nd"}),
    ("workspace_edit_file", {"relative_path": "src/a.py", "old_text": "missing", "new_text": "x"}),
    ("workspace_edit_file", {"relative_path": "src/a.py", "old_text": "first\nsecond", "new_text": "one\r\ntwo"}),
    ("workspace_edit_file", {"relative_path": "src/b.txt", "old_text": "line 1", "new_text": "LINE", "replace_all": True}),
    ("workspace_edit_file", {"relative_path": "src/b.txt", "old_text": "line 1", "new_text": "LINE"}),
    ("workspace_edit_file", {"relative_path": "src/new.py", "old_text": "", "new_text": "made\n"}),
    ("workspace_edit_file", {"relative_path": "empty.txt", "old_text": "", "new_text": "filled\n"}),
    ("workspace_edit_file", {"relative_path": "notes.md", "old_text": "", "new_text": "x"}),
    ("workspace_edit_file", {"relative_path": "src", "path": "a.py", "old_text": "third", "new_text": "3"}),
    ("workspace_edit_file", {"relative_path": "notes.md", "old_text": "body", "new_text": "body"}),
    ("workspace_multi_edit", {"relative_path": "notes.md", "edits": [{"old_text": "Title", "new_text": "Head"}, {"old_string": "body", "new_string": "text"}]}),
    ("workspace_multi_edit", {"relative_path": "notes.md", "edits": [{"old_text": "Title", "new_text": "Head"}, {"old_text": "nope", "new_text": "x"}]}),
    ("workspace_multi_edit", {"relative_path": "notes.md", "edits": []}),
    ("workspace_multi_edit", {"relative_path": "notes.md", "edits": ["junk"]}),
    ("workspace_replace_lines", {"relative_path": "src/a.py", "start_line": 2, "end_line": 2, "new_text": "middle"}),
    ("workspace_replace_lines", {"relative_path": "src/a.py", "start_line": 4, "end_line": 3, "new_text": "fourth"}),
    ("workspace_replace_lines", {"relative_path": "src/a.py", "start_line": 1, "end_line": 0, "new_text": "zero\n"}),
    ("workspace_replace_lines", {"relative_path": "src/a.py", "start_line": 1, "end_line": 3, "new_text": ""}),
    ("workspace_replace_lines", {"relative_path": "noeol.txt", "start_line": 2, "end_line": 1, "new_text": "tail"}),
    ("workspace_replace_lines", {"relative_path": "src/a.py", "start_line": 9, "end_line": 9, "new_text": "x"}),
]


def _files(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file()}


def _reset(root: Path, state: dict[str, bytes]) -> None:
    shutil.rmtree(root)
    for rel, data in state.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_bytes(data)


@pytest.mark.parametrize("name,args", WRITES, ids=lambda v: v if isinstance(v, str) else json.dumps(v)[:70])
def test_write_tools(project, rust_store, name, args) -> None:
    (project / "empty.txt").write_text("", encoding="utf-8")
    (project / "noeol.txt").write_text("only", encoding="utf-8")
    (project / "big.txt").write_text("".join(f"row {n}\n" for n in range(3000)), encoding="utf-8")
    start = _files(project)
    theirs = python_call(name, args)
    python_disk = _files(project)
    _reset(project, start)
    ours = rust_call(rust_store, project, name, args)
    if args.get("edits") == ["junk"]:
        same_refusal(ours, theirs, name, "edit")
        assert _files(project) == python_disk
        return
    # Only Rust's writer journals here (the Python one runs without the panel's adapters).
    drop = lambda r: {**r, "content": [{**b, "text": json.dumps({k: v for k, v in json.loads(b["text"]).items() if k != "changeset"}, ensure_ascii=False)} if not r["isError"] else b for b in r["content"]]}  # noqa: E731
    assert drop(ours) == drop(theirs)
    assert _files(project) == python_disk


_BAD_VERSE = """using { /Fortnite.com/Devices }
my_device := class(creative_device):
    Count : int = MakeCount()
    Check(X:int)<decides>:void =
        set Total = 1
    Helper(X:int):int = X
    OnBegin<override>()<suspends>:void =
        if (Helper(1) > 0, Check(2), x.Helper(3)):
            Print("hi // not a comment")
        for (_ : Items) {}
        Distance := 3.0
        Game : int = 1
        // old comment
        MyTimer.Reset()
        A : int = 4
        B := A / 2
        if (Y > 0):
            {}
        L := text_block{}
        Ok := vector3{}
        Flag : logic = true
        S := ToString(Flag)
        Items := array:
            1, 2
"""

VERSE_WRITES = [
    {"relative_path": "Content/Verse/Game/g.verse", "content": _BAD_VERSE},
    {"relative_path": "Content/Verse/ok.verse", "content": "using { /Fortnite.com/Devices }\nd := class(creative_device):\n    OnBegin<override>()<suspends>:void = {}\n"},
    {"relative_path": "Content/Verse/x.digest.verse", "content": "a // b\n"},
    {"relative_path": "Content/Verse/tabs.verse", "content": "f()<decides>:void =\n\tset X = 1\n\tf()\n", "pretty": True},
]


@pytest.mark.parametrize("args", VERSE_WRITES, ids=lambda v: v["relative_path"])
def test_a_verse_write_is_linted_as_python_lints_it(project, rust_store, args) -> None:
    (project / "Content/Verse/Game").mkdir(parents=True, exist_ok=True)
    start = _files(project)
    theirs = python_call("workspace_write_file", args)
    _reset(project, start)
    (project / "Content/Verse/Game").mkdir(parents=True, exist_ok=True)
    ours = rust_call(rust_store, project, "workspace_write_file", args)
    drop = lambda r: {**r, "content": [{**b, "text": json.dumps({k: v for k, v in json.loads(b["text"]).items() if k != "changeset"}, ensure_ascii=False)} for b in r["content"]]}  # noqa: E731
    assert drop(ours) == drop(theirs)


def _as(rust: Any, root: Path, name: str, args: dict[str, Any], **who: str) -> Any:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(root), **who}})
    assert status == 200, reply
    return json.loads(reply["content"][0]["text"]) if not reply.get("isError") and "content" in reply else reply


def _end_run(project: Path, run_id: str) -> None:
    """The agent turn's end, as the app records it in the ledger both backends share."""
    from backend.workspace.journal import FileChangeJournal
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    FileChangeJournal(_changesets_storage).end_run(run_id, "done", project_root=str(project))


def test_changesets_read_and_archive_an_agent_run(project, rust_store) -> None:
    agent = {"conv_id": "c1", "run_id": "run-1"}
    _as(rust_store, project, "workspace_write_file", {"relative_path": "new.txt", "content": "hello\n"}, **agent)
    runs = _as(rust_store, project, "changeset_list", {"conv_id": "c1"})["runs"]
    assert [(r["run_id"], r["conv_id"], r["files"], r["programs"], r["archived"]) for r in runs] == [("run-1", "c1", ["new.txt"], {"file": 1}, False)]
    seq = 1
    assert _as(rust_store, project, "changeset_contents", {"run_id": "run-1", "seq": seq}) == {"path": "new.txt", "before": None, "after": "hello\n"}
    refused = _as(rust_store, project, "changeset_archive", {"run_id": "run-1"}, conv_id="other", run_id="run-2")
    assert refused["isError"] and "Only the chat that made these changes" in refused["content"][0]["text"]
    bulk = _as(rust_store, project, "changeset_archive", {"conv_id": "c1"}, **agent)
    assert bulk["isError"] and "Bulk archive is for the user" in bulk["content"][0]["text"]
    _end_run(project, "run-1")  # an open run is never archived: its turn ends first
    assert _as(rust_store, project, "changeset_archive", {"run_id": "run-1"}, **agent) == {"ok": True, "updated": 1}
    assert _as(rust_store, project, "changeset_list", {"archived": "live"})["runs"] == []
    assert _as(rust_store, project, "changeset_list", {"archived": "archived"})["runs"][0]["revert_locked"] is True
    bad = _as(rust_store, project, "changeset_list", {"archived": "maybe"})
    assert bad["content"][0]["text"] == "Error executing tool changeset_list: archived must be all, live, or archived"


@pytest.mark.parametrize("args", [{}, {"topic": "all"}, {"topic": " PCG "}, {"topic": ""}, {"topic": "  "}, {"topic": "widgets"}, {"topic": "nope"}])
def test_editor_python_hints(project, rust_store, args) -> None:
    assert rust_call(rust_store, project, "uefn_editor_python_hints", args) == python_call("uefn_editor_python_hints", args)


# Titles no window has: the person's own windows are never listed or touched.
@pytest.mark.parametrize("name,args", [
    ("uefn_window_list", {"title_regex": "^no window is titled 7c1f3$"}),
    ("uefn_wait_window", {"title_regex": ""}),
    ("uefn_wait_window", {"title_regex": "^no window is titled 7c1f3$", "timeout": 1}),
])
def test_window_tools(project, rust_store, name, args) -> None:
    import sys

    if sys.platform != "win32":
        assert _as(rust_store, project, name, args) == {"error": f"{name} is not a Rust tool"}
        return
    assert rust_call(rust_store, project, name, args) == python_call(name, args)


def test_ducky_health_runs_in_the_app_or_passes_through(project, rust_store) -> None:
    reply = _as(rust_store, project, "ducky_health", {})
    assert reply == {"error": "ducky_health is not a Rust tool"} or "findings" in reply, reply


# Projects with no toolchain to run: nothing here starts cargo, tsc or a compiler.
@pytest.mark.parametrize("name,args", [
    ("code_detect_project", {}),
    ("code_detect_project", {"path": "src/a.py", "pretty": True}),
    ("code_list_errors", {}),
    ("code_list_errors", {"path": "src"}),
    ("code_list_errors", {"path": "src/a.py", "language": "rust"}),
    ("code_list_errors", {"path": "../outside"}),
])
def test_code_diagnostics(project, rust_store, name, args) -> None:
    same(rust_store, project, name, args)


@pytest.mark.parametrize("args", [{"path": ""}, {"path": "../outside.txt"}, {"path": "notes.md", "line": "x"}])
def test_code_open_file_refusals(project, rust_store, args) -> None:
    reply = _as(rust_store, project, "code_open_file", args)
    if reply == {"error": "code_open_file is not a Rust tool"}:
        return  # no app in this process: it passes through
    assert reply.get("isError") or reply == json.loads(first_text(python_call("code_open_file", args))), reply


# A project folder Claude Code has no logs for: nothing of the person's is read.
@pytest.mark.parametrize("args", [{}, {"days": 0}, {"days": "3", "pretty": True}, {"days": "x"}])
def test_token_audit_of_a_project_with_no_logs(project, rust_store, args) -> None:
    call = {"project": str(project / "no-logs-7c1f3"), **args}
    if args.get("days") == "x":
        same_refusal(rust_call(rust_store, project, "ducky_token_audit", call), python_call("ducky_token_audit", call), "ducky_token_audit", "days")
        return
    same(rust_store, project, "ducky_token_audit", call)


def test_the_other_seats_tools_join_the_rust_list(rust_store) -> None:
    status, reply = rust_store.request("/__rs/tools/list")
    assert status == 200
    names = {row["name"] for row in reply["tools"]}
    assert {"workspace_move_file", "workspace_delete_file", "changeset_revert", "changeset_export", "skill_read_subskill"} <= names
    assert any(n.startswith("sandbox_") for n in names) and any(n.startswith("ducky_terminal_") for n in names)


def test_a_write_leaves_a_restore_point_and_an_attributed_version(project, rust_store) -> None:
    from frontend.ui_web.verse_editor import file_history

    (project / "hist.txt").write_text("old\n")
    agent = {"conv_id": "c-hist-1", "run_id": "run-hist", "ducky_name": "Builder"}
    _as(rust_store, project, "workspace_write_file", {"relative_path": "hist.txt", "content": "new\n"}, **agent)
    entries = file_history.list_entries("hist.txt", str(project))
    assert [tuple(e.get(k) or "" for k in ("preview", "source", "conv_id", "ducky_name", "tool")) for e in entries] == [
        ("new", "agent", "c-hist-1", "Builder", "workspace_write_file"), ("old", "", "", "", "")]


def test_an_agent_read_is_noted_for_its_run(project, rust_store) -> None:
    from backend.workspace.journal import FileChangeJournal
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    agent = {"conv_id": "c-read-1", "run_id": "run-read"}
    _as(rust_store, project, "workspace_write_file", {"relative_path": "seen.txt", "content": "one\n"}, **agent)
    (project / "seen.txt").write_text("two\n")
    status, read = rust_store.request("/__rs/tools/call/workspace_read_file", {"args": {"relative_path": "seen.txt"}, "identity": {"project_root": str(project), **agent}})
    assert status == 200 and read["isError"] is False, read
    run = FileChangeJournal(_changesets_storage).get_run("run-read", project_root=str(project))
    assert "seen.txt" in run.get("seen", {})


def test_allow_everything_overrides_ask_before_changes(project, rust_store) -> None:
    from backend.store.repos import kv

    agent = {"conv_id": "c-ask-1", "run_id": "run-ask", "coding_agent": "codex"}
    kv.set_doc("workspace_state", "agent_mode:c-ask-1", "ask")
    kv.set_doc("workspace_state", "agent_allow:c-ask-1", ["*"])
    try:
        wrote = _as(rust_store, project, "workspace_write_file", {"relative_path": "allowed.txt", "content": "ok\n"}, **agent)
        assert wrote.get("bytes_written") == 3 and wrote["changeset"]["outcome"] == "ok", wrote
        assert (project / "allowed.txt").read_text() == "ok\n"
    finally:
        kv.delete_doc("workspace_state", "agent_allow:c-ask-1")
        kv.delete_doc("workspace_state", "agent_mode:c-ask-1")


def _answer_card(rust: Any, chat: str, choice: str, note: str = "") -> dict[str, Any]:
    """Wait for the approval card in ``chat`` and answer it as the person; the card as the windows
    show it (Rust keeps an open question in ``meta``)."""
    from backend.store import db

    question = None
    for _ in range(200):
        question = rust.request("/__rs/ui_rpc/pending_question", {"conv_id": chat})[1].get("result")
        if question:
            break
        time.sleep(0.05)
    assert question, f"no card in chat {chat}"
    (kept,) = db.connect().execute("SELECT value FROM meta WHERE key = 'ui_rpc:questions'").fetchone()
    card = json.loads(kept)[question["request_id"]]
    answer = {"ok": True, "answers": {"agent_permission": {"selected": [choice], "text": note}}}
    status, said = rust.request("/__rs/ui_rpc/respond", {"request_id": question["request_id"], "payload": answer})
    assert status == 200 and said == {"ok": True, "result": True}
    return card


def test_a_file_outside_the_projects_asks_the_person_instead_of_refusing(project, rust_store, tmp_path_factory) -> None:
    """The old app asked 'Allow ... to use files in this folder?'; the new one refused every such
    path with 'The person did not lend this folder', also in a chat that allows everything."""
    from backend.store.repos import kv

    outside = tmp_path_factory.mktemp("elsewhere")  # beside the test's app data, outside every project
    (outside / "a.txt").write_text("from elsewhere\n", encoding="utf-8")
    path = str(outside / "a.txt")

    def call(name: str, args: dict[str, Any], **who: str) -> dict[str, Any]:
        status, reply = rust_store.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(project), **who}})
        assert status == 200, reply
        return reply

    def asked(name: str, args: dict[str, Any], choice: str, note: str = "") -> tuple[dict[str, Any], dict[str, Any]]:
        out: dict[str, Any] = {}
        asking = threading.Thread(target=lambda: out.update(reply=call(name, args, conv_id="lend-chat")))
        asking.start()
        card = _answer_card(rust_store, "lend-chat", choice, note)
        asking.join(20)
        assert "reply" in out, "the tool never answered"
        return out["reply"], card

    # No chat: nobody to ask, and the answer says so instead of blaming the person.
    nobody = call("workspace_read_file", {"path": path})
    assert nobody["isError"] and first_text(nobody).startswith("Error executing tool workspace_read_file: Path is outside allowed workspace folders: ")
    assert "Tell the person their folder is outside their Ducky projects." in first_text(nobody) and "did not lend" not in first_text(nobody)

    # A chat: one card naming the folder. "No" reaches the agent with the person's words.
    refused, card = asked("workspace_read_file", {"path": path}, "deny", "not that one")
    assert "It is outside your Ducky projects." in json.dumps(card) and str(outside).replace("\\", "\\\\") in json.dumps(card)
    assert refused["isError"] and "The person said no to" in first_text(refused) and "and said: not that one" in first_text(refused)

    # "Allow once" lends the folder: the read answers, and the next calls there need no card.
    read, _ = asked("workspace_read_file", {"path": path}, "once")
    assert not read["isError"] and first_text(read).endswith("from elsewhere\n"), read
    found = call("workspace_find", {"pattern": "*.txt", "path": str(outside)}, conv_id="lend-chat")
    assert not found["isError"] and "a.txt" in first_text(found), found
    wrote = call("workspace_write_file", {"path": str(outside / "b.txt"), "content": "new\n"}, conv_id="lend-chat")
    assert not wrote["isError"] and (outside / "b.txt").read_text(encoding="utf-8") == "new\n", wrote

    # A chat that allows everything is never asked; a system folder is never offered at all.
    kv.set_doc("workspace_state", "agent_allow:lend-all", ["*"])
    try:
        free = call("workspace_read_file", {"path": path}, conv_id="lend-all")
        assert not free["isError"] and first_text(free).endswith("from elsewhere\n"), free
        # Windows: its system folder. Elsewhere `/win.ini` doesn't exist and a missing `/x` reads
        # as project-relative, so a real file in a hidden folder (never lent on any OS) stands in,
        # beside `outside` rather than in it: the read above lent `outside` to this chat.
        if os.environ.get("WINDIR"):
            never = Path(os.environ["WINDIR"]) / "win.ini"
        else:
            never = tmp_path_factory.mktemp("hidden") / ".private" / "key.txt"
            never.parent.mkdir()
            never.write_text("secret\n", encoding="utf-8")
        system = call("workspace_read_file", {"path": str(never)}, conv_id="lend-all")
        assert system["isError"] and "Ducky never opens system, app-data, hidden or whole-user folders." in first_text(system)
    finally:
        kv.delete_doc("workspace_state", "agent_allow:lend-all")


def test_a_group_lists_its_runs_and_its_leader_archives_them(project, rust_store) -> None:
    member = {"conv_id": "c1", "run_id": "run-g", "group_id": "g1", "leader_conv_id": "l1"}
    _as(rust_store, project, "workspace_write_file", {"relative_path": "g.txt", "content": "hi\n"}, **member)
    assert [r["run_id"] for r in _as(rust_store, project, "changeset_list", {"group_id": "g1"})["runs"]] == ["run-g"]
    assert _as(rust_store, project, "changeset_list", {"group_id": " g2 "})["runs"] == []
    other = _as(rust_store, project, "changeset_archive", {"run_id": "run-g"}, conv_id="l2", leader_conv_id="l2", group_id="g2")
    assert other["isError"] and "Only the chat that made these changes" in other["content"][0]["text"]
    _end_run(project, "run-g")
    lead = {"conv_id": "l1", "leader_conv_id": "l1", "group_id": "g1"}
    assert _as(rust_store, project, "changeset_archive", {"run_id": "run-g"}, **lead) == {"ok": True, "updated": 1}


def test_every_write_tool_refuses_a_member_outside_its_lane(project, rust_store) -> None:
    """1.2.555: the setting said Blocks, each answer said in_lane false, and the file was written."""
    from backend.store.repos import chats
    from frontend.settings import PanelSettings

    def chat(conv_id: str, **fields: Any) -> None:
        chats.conv_save("_no_project", {"id": conv_id, "title": conv_id, "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0, **fields}, messages=None)

    def mode(pick: str) -> None:
        settings = PanelSettings.load()
        settings.write_lanes_mode = pick
        settings.save()

    def call(who: str, name: str, **args: Any) -> dict[str, Any]:
        status, reply = rust_store.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {"project_root": str(project), "conv_id": who, "run_id": f"run-{who}"}})
        assert status == 200, reply
        return reply

    chat("lane-hub", is_group=True, leader_conv_id="lane-lead", group_members=[
        {"member_conv_id": "lane-lead"},
        {"member_conv_id": "lane-a", "write_allowed": ["Alpha/**"]},
        {"member_conv_id": "lane-ro", "write_allowed": []},
    ])
    for member in ("lane-lead", "lane-a", "lane-ro"):
        chat(member, parent_conv_id="lane-hub")
    for folder in ("Alpha", "Bravo"):
        (project / folder).mkdir()
        (project / folder / "a.txt").write_text("one\n", encoding="utf-8")
    before = _files(project)

    outside = [
        ("workspace_write_file", {"relative_path": "Bravo/new.txt", "content": "x\n"}),
        ("workspace_write_file", {"path": str(project / "Bravo" / "a.txt"), "content": "x\n"}),
        ("workspace_edit_file", {"relative_path": "Bravo/a.txt", "old_text": "one", "new_text": "two"}),
        ("workspace_multi_edit", {"relative_path": "Bravo/a.txt", "edits": [{"old_text": "one", "new_text": "two"}]}),
        ("workspace_replace_lines", {"relative_path": "Bravo/a.txt", "start_line": 1, "end_line": 1, "new_text": "two"}),
        ("workspace_move_file", {"source": "Alpha/a.txt", "destination": "Bravo/b.txt"}),
        ("workspace_delete_file", {"relative_path": "Bravo/a.txt"}),
    ]
    for picked in ("", "enforce"):  # never touched, and picked again: a save of the default leaves no row
        if picked:
            mode("shadow")
            mode(picked)
        for who in ("lane-a", "lane-ro"):
            for name, args in outside:
                reply = call(who, name, **args)
                assert reply["isError"] and "Out of lane: " in first_text(reply), (picked, who, name, reply)
    assert call("lane-ro", "workspace_write_file", relative_path="Alpha/a.txt", content="x\n")["isError"]
    assert _files(project) == before, "a refused write changes nothing on disk"

    inside = json.loads(first_text(call("lane-a", "workspace_write_file", relative_path="Alpha/a.txt", content="two\n")))
    assert inside["in_lane"] is True and (project / "Alpha" / "a.txt").read_text(encoding="utf-8") == "two\n"
    assert not call("lane-lead", "workspace_write_file", relative_path="Bravo/a.txt", content="lead\n")["isError"], "no lane: free"
    mode("shadow")
    flagged = json.loads(first_text(call("lane-a", "workspace_write_file", relative_path="Bravo/a.txt", content="flag\n")))
    assert flagged["in_lane"] is False and (project / "Bravo" / "a.txt").read_text(encoding="utf-8") == "flag\n"


def test_a_release_script_waits_for_the_release_workflow_holding_its_plugin(project, rust_store, monkeypatch) -> None:
    from types import SimpleNamespace

    from backend.automations import live_runs
    from backend.tools.panel import ducky_panel_terminal as term
    from backend.tools.panel import panel_ai_plugins

    repo = project / "release-kit-7c1f3"
    (repo / "scripts").mkdir(parents=True)
    (repo / "plugin.json").write_text(json.dumps({"id": "release-kit-7c1f3"}), encoding="utf-8")
    monkeypatch.setattr(term, "_terminal_manager", lambda: SimpleNamespace(get_session=lambda sid: None))
    monkeypatch.setattr(term, "_terminal_chat", lambda conv_id: "")
    release = {"session_id": "s-none", "command": f'py -3 "{repo.as_posix()}/scripts/release.py" --publish'}
    free = first_text(rust_call(rust_store, project, "ducky_terminal_run", release))
    assert "Not run" not in free  # nothing holds it: the run goes on (no window terminal here)
    live_runs.start("wf-rel", "7f3a")
    panel_ai_plugins.start_release_run("release-kit-7c1f3", "wf-rel", "7f3a")
    try:
        busy = same(rust_store, project, "ducky_terminal_run", release)
        assert "release-kit-7c1f3: release workflow 7f3a is running" in first_text(busy)
        other = first_text(rust_call(rust_store, project, "ducky_terminal_run", {"session_id": "s-none", "command": "py -3 -m pytest -q"}))
        assert "Not run" not in other
    finally:
        (panel_ai_plugins._releases_dir() / "release-kit-7c1f3.json").unlink(missing_ok=True)
