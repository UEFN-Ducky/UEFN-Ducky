"""Core tools on both backends: the same call gives the same ``CallToolResult``.

Python runs the tool the way its MCP server does past the gates (``FastMCP.call_tool``),
Rust answers ``/__rs/tools/call/<name>``. Both see one temp project and one temp app
data folder; nothing reaches the person's own projects or a running UEFN.
"""

from __future__ import annotations

import asyncio
import json
import shutil
import subprocess
from pathlib import Path
from typing import Any

import pytest

from .test_tools_contract import contract

RUST_TOOLS = ("workspace_read_file", "workspace_read_files", "workspace_git", "workspace_list_dir", "workspace_file_outline",
              "workspace_search", "workspace_find", "workspace_tree")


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


def test_rust_lists_its_tools_with_the_contract_schemas(rust_store) -> None:
    status, reply = rust_store.request("/__rs/tools/list")
    assert status == 200
    rows = {row["name"]: row for row in reply["tools"]}
    assert set(RUST_TOOLS) <= set(rows)
    for name, row in rows.items():
        assert row["description"] == contract()[name]["description"]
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
    import os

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
    {"pattern": "second", "glob": "*.py", "output_mode": "files"},
    {"pattern": "second", "glob": "src/**/*.py", "output_mode": "count"},
    {"pattern": "line 20", "path": "src/b.txt", "max_results": 3},
    {"pattern": "second", "format": "json", "context": 1},
    {"pattern": "second", "path": "src", "output_mode": "files", "format": "json", "pretty": True},
    {"pattern": " "},
    {"pattern": "x", "output_mode": "lines"},
    {"pattern": "SECRET", "path": ".env"},
]
FINDS = [
    {},
    {"pattern": "*.py"},
    {"pattern": "src/**/*.py", "pretty": True},
    {"pattern": "deep"},
    {"pattern": "*", "max_results": 2},
    {"pattern": "*.py", "path": "src/deep"},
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
