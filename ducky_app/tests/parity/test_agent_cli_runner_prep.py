"""A coding-agent turn's prep: Rust (`cli/runner/prep.rs`) answers as `coding_agents/runner.py`
on sessions, the bootstrap paste, Claude's dead-session check, pictures, history and steered
messages, over a temp home and chat folder.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

ROOT = "C:\\Work\\My Island"


def _conv(doc: dict[str, Any]) -> SimpleNamespace:
    return SimpleNamespace(**{"id": "c1", "messages": [], "upstream_session_id": "", "rules_app_version": "", **copy.deepcopy(doc)})


def _doc(conv: SimpleNamespace) -> dict[str, Any]:
    return dict(vars(conv))


def _log(home: Path, session: str, lines: list[Any]) -> str:
    folder = home / ".claude" / "projects" / "C--Work-My-Island"
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / f"{session}.jsonl"
    path.write_text("x" * 500_000 + "\n" + "\n".join(line if isinstance(line, str) else json.dumps(line) for line in lines) + "\n", encoding="utf-8")
    return str(path)


def test_prep_matches(rust, monkeypatch, tmp_path) -> None:  # noqa: F811
    from backend.agent.coding_agents import runner
    from frontend.ui_web.chats import store

    home, chats = tmp_path / "home", tmp_path / "chats"
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setattr(store, "get_conversations_dir", lambda root=None: chats)
    (chats / "c1" / "attachments").mkdir(parents=True)
    for name in ("a.png", "f1.jpg"):
        (chats / "c1" / "attachments" / name).write_bytes(b"x")

    pending = {"attachment": {"type": "deferred", "pendingMcpServers": ["uefn"], "failedMcpServers": []}}
    logs = [
        _log(home, "s-pending", ["noise", pending, "{bad json pendingMcpServers"]),
        _log(home, "s-healed", [pending, {"pendingMcpServers": [], "failedMcpServers": ["other"]}]),
        _log(home, "s-failed", [{"attachment": {"failedMcpServers": ["uefn"]}}]),
        str(home / "missing.jsonl"),
    ]
    called = {"role": "assistant", "blocks": [{"type": "tool_call", "name": "mcp__uefn__ping"}]}
    quiet = {"role": "assistant", "blocks": [{"type": "text", "text": "hi"}]}
    dead = [
        {"conv": {"upstream_session_id": "claude_code:s-pending", "messages": [quiet]}, "agent": "claude_code"},
        {"conv": {"upstream_session_id": "claude_code:s-pending", "messages": [called, {"role": "user"}]}, "agent": "claude_code"},
        {"conv": {"upstream_session_id": "claude_code:s-healed", "messages": []}, "agent": "claude_code"},
        {"conv": {"upstream_session_id": "codex:s-pending", "messages": []}, "agent": "codex"},
        {"conv": {"upstream_session_id": "claude_code:s-failed", "messages": [called, quiet]}, "agent": "claude_code"},
    ]
    bootstrap = [
        {"conv": {"rules_app_version": "1.2"}, "prompt": "go", "system": "rules", "version": "1.2", "session": "s", "agent": "codex"},
        {"conv": {}, "prompt": "go", "system": " rules \n", "version": "1.3", "session": "s", "agent": "codex"},
        {"conv": {}, "prompt": "go", "system": "rules", "version": "1.3", "session": "s", "agent": "claude_code"},
        {"conv": {}, "prompt": "go", "system": "rules", "version": "1.3", "session": " ", "agent": "cursor"},
        {"conv": {}, "prompt": "go", "system": "  ", "version": "1.3", "session": "s", "agent": "cursor"},
    ]
    sessions = [{"conv": {"upstream_session_id": v}, "agent": a} for v, a in
                [(" codex: abc ", "codex"), ("codex:abc", "cursor"), ("noprefix", "codex"), ("", "codex"), ("claude_code:a:b", "claude_code")]]
    user = {"role": "user", "content": "look", "attachments": [
        {"kind": "image", "path": "attachments/a.png"}, {"kind": "image", "path": "attachments/gone.png"},
        {"kind": "video", "frames": [{"path": "attachments/f1.jpg"}, "x", {"path": ""}]}, {"kind": "file", "path": "attachments/a.png"}, "junk"]}
    images = [{"messages": [user]}, {"messages": [user, {"role": "assistant"}]}, {"messages": [{"role": "user", "attachments": []}]}, {"messages": []}]
    history = [
        {"conv": {"messages": [{"role": "user", "content": "first"}, {"role": "assistant", "content": "answer " * 50}, {"role": "user", "content": "now"}]}, "max": 120},
        {"conv": {"messages": [{"role": "user", "content": "only"}]}},
        {"conv": {"messages": [{"role": "user", "content": "a"}, {"role": "assistant", "content": "b"}, {"role": "user", "content": "c"}]}},
    ]
    merge = [
        {"final": [{"type": "text"}, {"type": "tool_call", "id": "t1"}, {"type": "user", "text": "old"}, {"type": "text"}],
         "live": [{"type": "user", "text": "s1", "after": "t1"}, {"type": "text"}, {"type": "user", "text": "s2", "after": "nope"}, {"type": "user", "text": "s3"}]},
        {"final": [], "live": [{"type": "user", "text": "only"}]},
    ]
    slugs = [ROOT, " /home/a b/x ", ""]
    models = [" Default ", "opus", "", " gpt-5 "]

    def boot(c: dict[str, Any]) -> dict[str, Any]:
        conv = _conv(c["conv"])
        text = runner.inject_bootstrap_if_stale(conv, c["prompt"], c["system"], app_version=c["version"], session_id=c["session"], agent_id=c["agent"])
        return {"text": text, "conv": _doc(conv)}

    def drop(c: dict[str, Any]) -> dict[str, Any]:
        conv = _conv(c["conv"])
        session = runner.drop_dead_claude_session(conv, c["agent"], ROOT)
        return {"session": session, "conv": _doc(conv)}

    def merged(c: dict[str, Any]) -> list[dict[str, Any]]:
        blocks = copy.deepcopy(c["final"])
        runner.merge_steered_blocks(blocks, c["live"])
        return blocks

    want = {
        "bootstrap": [boot(c) for c in bootstrap],
        "sessions": [runner.read_session_id(_conv(c["conv"]), c["agent"]) for c in sessions],
        "slugs": [runner.claude_project_slug(r) for r in slugs],
        "models": [runner._normalize_launch_model("nobody", m) for m in models],
        "logs": [runner.uefn_mcp_pending_in_log(Path(p)) for p in logs],
        "dead": [drop(c) for c in dead],
        "images": [runner.collect_image_paths(_conv(c)) for c in images],
        "history": [runner.build_history_prefix(_conv(c["conv"]), **({"max_chars": c["max"]} if "max" in c else {})) for c in history],
        "merge": [merged(c) for c in merge],
    }
    full = lambda doc: {"id": "c1", "messages": [], "upstream_session_id": "", "rules_app_version": "", **doc}  # noqa: E731
    status, got = rust.request("/__rs/cli/runner_prep", {
        "bootstrap": [{**c, "conv": full(c["conv"])} for c in bootstrap],
        "sessions": sessions, "slugs": slugs, "models": models, "logs": logs,
        "dead": [{**c, "conv": full(c["conv"]), "root": ROOT, "home": str(home)} for c in dead],
        "images": [{"conv": full(c), "dir": str(chats / "c1")} for c in images],
        "history": [{**c, "conv": full(c["conv"])} for c in history],
        "merge": merge,
    })
    assert status == 200 and got.pop("ok") is True, got
    for key, value in want.items():
        assert got[key] == value, key
    # The cases reach every branch: a dropped session, found pictures, a pasted bootstrap.
    assert want["dead"][0]["session"] == "" and want["dead"][1]["session"] == "s-pending"
    assert len(want["images"][0]) == 2 and want["bootstrap"][1]["text"].startswith("## Ducky bootstrap")
