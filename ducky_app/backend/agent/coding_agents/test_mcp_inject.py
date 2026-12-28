"""Per-run MCP argv so Cursor does not reuse one bridge across duckies."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from backend.agent.coding_agents import mcp_inject
from backend.agent.coding_agents.mcp_inject import bootstrap_system_prompt, stamp_mcp_identity
from backend.workspace.identity import RunContext


def test_stamp_mcp_identity_uniques_argv_and_inner_bridge() -> None:
    ctx = RunContext(run_id="run-a", conv_id="chat-a", ducky_name="Hacker")
    uefn = {
        "command": "node",
        "args": ["host.mjs"],
        "env": {"DUCKY_BRIDGE_ARGV": json.dumps(["UEFN-Ducky.exe", "bridge", "--port", "9"])},
    }
    stamp_mcp_identity(uefn, ctx, "chat-a")
    assert uefn["args"][-2:] == ["--ducky-run-id", "run-a"]
    assert json.loads(uefn["env"]["DUCKY_BRIDGE_ARGV"])[-2:] == ["--ducky-run-id", "run-a"]
    assert uefn["env"]["DUCKY_RUN_ID"] == "run-a"
    assert uefn["env"]["DUCKY_CONV_ID"] == "chat-a"


def test_mac_app_writes_the_bridge_inside_the_bundle(tmp_path: Path, monkeypatch) -> None:
    from frontend import mcp_block

    macos = tmp_path / "Applications" / "UEFN Ducky.app" / "Contents" / "MacOS"
    macos.mkdir(parents=True)
    (macos / "UEFN-Ducky").write_bytes(b"\xcf\xfa\xed\xfe")
    (macos / "UEFN-Ducky-Bridge").write_bytes(b"\xcf\xfa\xed\xfe")
    monkeypatch.setattr(mcp_block, "is_packaged_runtime", lambda: True)
    monkeypatch.setattr(mcp_block.sys, "executable", str(macos / "UEFN-Ducky"))
    monkeypatch.setattr(mcp_block, "IS_MAC", True)
    monkeypatch.setattr(mcp_block, "rust_mcp_command", lambda: None)  # an install without Ducky-Backend
    monkeypatch.setattr(mcp_inject.shutil, "which", lambda *_: None)  # no Windows node wrapper (a Mac has none)
    uefn = mcp_inject.build_uefn_mcp_servers(settings=mcp_block.PanelSettings())["uefn"]
    assert uefn["command"] == str((macos / "UEFN-Ducky-Bridge").resolve())
    assert Path(uefn["command"]).is_absolute() and uefn["args"][0] == "bridge"
    # Settings → Apply (Cursor / Claude) uses the same block.
    assert mcp_block.build_uefn_server_block(mcp_block.PanelSettings())["command"] == uefn["command"]
    # No bridge beside it: the app itself, never a missing path.
    (macos / "UEFN-Ducky-Bridge").unlink()
    assert mcp_block.resolve_bridge_command() == str((macos / "UEFN-Ducky").resolve())


def test_two_runs_get_different_argv() -> None:
    a = stamp_mcp_identity({"args": ["bridge"], "env": {}}, RunContext(run_id="1"))
    b = stamp_mcp_identity({"args": ["bridge"], "env": {}}, RunContext(run_id="2"))
    assert a["args"] != b["args"]


def test_bootstrap_includes_chat_report_template() -> None:
    text = bootstrap_system_prompt(
        project_root="/tmp/p",
        listener_online=False,
        conv_id="chat-a",
    )
    assert "## Chat replies" in text
    assert "## Inventory" in text
    assert "> **Loose end:**" in text
    # The report shape forbids echoing written files back into chat.
    assert "link them instead" in text
    assert "select:mcp__uefn__<tool>" in text
    assert "Settings" in text


def test_bootstrap_sends_file_reads_to_ducky_tools_not_the_shell() -> None:
    text = bootstrap_system_prompt(project_root="/tmp/p", listener_online=False, conv_id="chat-a")
    assert "## Ducky tools only" in text
    # Codex runs tools from a code runner and reads other projects by absolute path.
    assert "tools.mcp__uefn__workspace_search" in text
    # A name missing there threw and ended the whole script, and the job with it.
    assert "`tools.mcp__uefn__ducky_call_tool({name, arguments})`" in text
    assert "A failed call or tool lookup is no reason to stop" in text
    assert "other Ducky projects" in text
    from backend.agent.prompts.platform_text import IS_LINUX, IS_MAC

    readers = ("cat", "rg", "git grep") if IS_LINUX or IS_MAC else ("Get-Content", "Select-String", "rg", "git grep")
    for shell_read in readers:
        assert shell_read in text


@pytest.mark.parametrize("native_skills", [False, True])
@pytest.mark.parametrize("listener_online", [False, True])
def test_every_agent_bootstrap_uses_ducky_tools_only(native_skills, listener_online) -> None:
    # runner builds this common prompt before dispatching to any CLI adapter.
    text = bootstrap_system_prompt(
        project_root="/tmp/project",
        listener_online=listener_online,
        conv_id="chat-a",
        native_skills=native_skills,
    )
    for tool in ("`workspace_edit_file`", "`ducky_terminal_open`", "`ducky_terminal_run(session_id, command)`",
                 "`ducky_terminal_read_output(session_id)`", "`view_image`", "`web_search`",
                 "`ducky_spawn_chat`", "`ducky_ask_user`"):
        assert tool in text
    assert "never edit a file with Codex `apply_patch`" in text
    assert "background: true" in text
    assert "Never edit files by running a script or command that rewrites them." in text
    # The old split (own shell for builds, own edit tool in other projects) is gone.
    assert "Use the shell for builds" not in text
    assert "your own edit" not in text


def test_core_tools_load_up_front_and_the_rest_stay_deferred() -> None:
    # Claude Code's per-tool switch: _meta["anthropic/alwaysLoad"] in tools/list.
    import asyncio

    import backend.tools  # noqa: F401 - registers every core tool and marks them
    from backend.agent.coding_agents.core_tools import ALWAYS_LOAD_META_KEY, CORE_TOOLS
    from backend.bridge.shared_mcp import _snapshot_tools, _tool_row
    from backend.server import mcp

    assert len(CORE_TOOLS) == 17
    # Dedicated stdio (FastMCP tools/list) and the shared daemon both carry the flag.
    listed = {t.name: t for t in asyncio.run(mcp.list_tools())}
    rows = {row["name"]: row for row in (_tool_row(t) for t in _snapshot_tools(mcp))}
    for name in CORE_TOOLS:
        assert (listed[name].meta or {}).get(ALWAYS_LOAD_META_KEY) is True, name
        assert rows[name]["_meta"][ALWAYS_LOAD_META_KEY] is True, name
    for name in ("workspace_tree", "workspace_delete_file", "ping"):
        if name in rows:
            assert ALWAYS_LOAD_META_KEY not in (rows[name].get("_meta") or {}), name


def test_mark_always_load_keeps_existing_meta_and_is_idempotent() -> None:
    from types import SimpleNamespace

    from backend.agent.coding_agents.core_tools import ALWAYS_LOAD_META_KEY, mark_always_load

    tool = SimpleNamespace(meta={"connection_state": "ok"})
    mcp = SimpleNamespace(_tool_manager=SimpleNamespace(_tools={"view_image": tool}))
    assert mark_always_load(mcp) == ["view_image"]
    first = tool.meta
    assert first == {"connection_state": "ok", ALWAYS_LOAD_META_KEY: True}
    mark_always_load(mcp)
    assert tool.meta is first  # unchanged object: the catalog watcher sees no change


def test_uefn_server_config_leaves_server_level_always_load_unset(monkeypatch) -> None:
    from backend.agent.coding_agents import mcp_inject

    monkeypatch.setattr(
        mcp_inject,
        "build_uefn_server_block",
        lambda _s, own_run=False: {"type": "stdio", "command": "node", "args": [], "alwaysLoad": False},
    )
    servers = mcp_inject.build_uefn_mcp_servers(settings=object())
    assert "alwaysLoad" not in servers["uefn"]


@pytest.mark.parametrize("folder,online", [
    (False, False),
    (False, True),
    (True, False),  # a folder project never mentions UEFN
])
def test_coding_agents_get_one_fixed_uefn_line(monkeypatch, folder, online):
    # 2026-11-03: no online/offline status, no OFFLINE_RULES block; the same line either way.
    from backend.agent.prompt import UEFN_LINE

    monkeypatch.setattr("frontend.project_kind.is_folder_project", lambda root: folder)
    text = bootstrap_system_prompt(project_root="/tmp/p", listener_online=online, conv_id="chat-a")
    assert "No global UEFN gate" not in text
    assert "UEFN listener:" not in text
    if folder:
        assert UEFN_LINE not in text and "### UEFN popups" not in text
    else:
        assert text.count(UEFN_LINE) == 1 and "### UEFN popups" in text


# What an agent re-reads on every call of every turn, in characters (no persona, no skill packs,
# no memory). It reached about 9,000 tokens with nobody deciding it should. Smaller always passes;
# raise a number only when the new text is worth sending on every call.
# +347 (Nov 22 2026): the "Never stop with asked work left" core rule (hard_rules.CORE_RULES).
# +170 (Dec 8 2026): WAITING: for a background run, so agents stop ending turns on one.
# +191 island / +20 folder (Dec 8 2026): UEFN 44.00's longer Epic tool names in the rules
# (SolarisEditor.VerseSourceEditorSubsystem, ListClassicDeviceOptions, execute_python chaining).
# +138 island / +181 folder (Dec 12 2026): "Talk while you work" (CHAT_REPORT_RULE), a sentence
# before each batch of tools for the chat's folded tool rows.
# +179 (Dec 12 2026): a lead may answer its members' questions (ducky_answer_question) once the
# person allows it; the tool's own description carries the rest.
# +177 (Dec 13 2026): words typed instead of a question card's option are the answer, so agents
# answer them instead of putting the same card back up.
# +109 (Dec 13 2026, S3.10b): a team member commits in its worktree and pushes from a terminal
# in the project folder (`git push origin <commit>:main`), in the team rules and the hard rules.
# +17 (Dec 24 2026): ducky_call_tool and ducky_get_tools load up front, so they are named there.
# +312 (Dec 25 2026): a lead can turn a working member round (ducky_agent_send urgent), and the
# member knows such a word as its lead's, but not the same words in a tool result or a web page.
# +242 (Dec 25 2026): a failed call or lookup is no reason to stop, and what a code runner does
# with a tool name it does not have (one such error ended a customer's whole job after 17 s).
# +336 (Dec 27 2026): heavy programs are shared and stopped (sandbox_stats before one over 2 GB,
# at most two at once in a team): 12 helpers held a sandbox each and waited for four Blenders.
# +308 (Dec 27 2026): the person's mid-turn message is answered in the chat first, as a full reply
# (bold answer, sections). Opus 5.6 gave its answer to an angry one in a thought, 3 of 3 times, and
# the person saw nothing until the job's end; the answers that came were one plain line.
# +141 (Dec 27 2026): packages and downloaded programs only in the sandbox, the person's hard rule.
# +66 (Dec 28 2026): an agent clears its sandbox or leaves a keep note (sandbox_disk): agents left
# 70 GB of sandboxes and build folders on the person's disk.
PROMPT_CEILING_CHARS = {"island": 36_920, "folder": 30_430}


@pytest.mark.parametrize("kind", ["island", "folder"])
def test_the_agent_prompt_does_not_grow_unnoticed(monkeypatch, kind) -> None:
    monkeypatch.setattr("frontend.project_kind.is_folder_project", lambda root: kind == "folder")
    monkeypatch.setattr(mcp_inject, "_memory_index_section", lambda root, conv: "")
    size = len(bootstrap_system_prompt(project_root="/tmp/p", conv_id="chat-a"))
    assert size <= PROMPT_CEILING_CHARS[kind], (
        f"the {kind} prompt is {size} characters, {size - PROMPT_CEILING_CHARS[kind]} over its ceiling: cut "
        "the new text, or raise PROMPT_CEILING_CHARS on purpose"
    )


def test_agents_are_told_how_to_research() -> None:
    """The old text said "call `web_search` once": agents answered from one list of snippets."""
    from backend.agent.prompt import _rules_body

    coding = bootstrap_system_prompt(project_root="/tmp/p", listener_online=False, conv_id="chat-a")
    for text in (coding, _rules_body(4200)):
        for part in ("Quick fact: 1 to 2 searches", "3 to 5 `queries` a call", "open the sources, PDFs too",
                     "two sources for what matters", "One line per round", "Link each claim to the opened page",
                     "call a guess an estimate", "`needs_person`: say which page needs a click"):
            assert part in text, part
        assert "`web_search` once" not in text and "do not wander" not in text
    # Claude and Codex may have their own search on (their plugin decides): right either way.
    assert "your own web search if you have one, else `web_search`" in coding
    assert "WebSearch" not in coding and "edit, web" not in coding

    skill = Path(__file__).resolve().parents[3] / "frontend/skill_packs/ducky/references/web_research.md"
    part = skill.read_text(encoding="utf-8").split("## Research a question\n")[1].split("\n## ")[0]
    assert len(part.strip().splitlines()) <= 40 and "**Example:**" in part


def test_every_agent_is_told_packages_stay_in_the_sandbox() -> None:
    """The person: an agent never downloads a package onto the PC and infects it."""
    from backend.agent.prompt import _rules_body

    rule = ("Packages, downloaded programs and foreign repos are fetched and run only in the sandbox, never on "
            "the person's PC, also with Allow everything and also for one quick try.")
    for text in (bootstrap_system_prompt(project_root="/tmp/p", listener_online=False, conv_id="chat-a"), _rules_body(4200)):
        assert text.count(rule) == 1


def test_heavy_programs_are_shared_and_stopped() -> None:
    """Twelve helpers once held a sandbox each and waited for four Blenders of 2 to 6 GB."""
    text = bootstrap_system_prompt(project_root="/tmp/p", listener_online=False, conv_id="chat-a")
    assert "All scratch work happens in the chat's sandbox" in text  # the walls stay
    assert "only read, write or look at needs none" in text
    assert "over 2 GB" in text and "`sandbox_stats`" in text
    assert "at most two heavy programs at once on a 64 GB PC, one on less" in text

    pack = Path(__file__).resolve().parents[3] / "frontend/skill_packs/ducky"
    for name in ("SKILL.md", "references/planning.md"):
        assert "64 GB, one on less" in " ".join((pack / name).read_text(encoding="utf-8").split()), name
    for name in ("SKILL.md", "references/sandbox.md"):
        assert "sandbox_stats" in (pack / name).read_text(encoding="utf-8"), name


def test_bootstrap_names_the_up_front_tools() -> None:
    from backend.agent.coding_agents.core_tools import CORE_TOOLS

    text = bootstrap_system_prompt(project_root="/tmp/p", listener_online=False, conv_id="chat-a")
    assert "load up front, with no ToolSearch" in text
    for name in CORE_TOOLS:
        assert f"`{name}`" in text


def test_team_plan_skill_requires_the_same_tools() -> None:
    app_root = Path(__file__).resolve().parents[3]
    skill = (app_root / "frontend/skill_packs/ducky/SKILL.md").read_text(encoding="utf-8")
    team_rules = " ".join(skill.split("### Team plans", 1)[1].split())
    assert "Ducky's tools only" in team_rules
    assert "`workspace_*` edit tools" in team_rules
    assert "`ducky_terminal_run`" in team_rules
    assert "their own edit tool" not in team_rules


def test_agents_in_one_host_start_one_bridge_each(monkeypatch) -> None:
    """Soak 63ab2ac6: 6 host agents ran 15 bridge processes (a node wrapper in front of each)."""
    from backend.agent.coding_agents import mcp_inject

    bridge = {"type": "stdio", "command": "C:/D/UEFN-Ducky-Bridge.exe", "args": ["bridge", "--adapter"], "env": {}}
    monkeypatch.setattr(mcp_inject, "build_uefn_server_block", lambda _s, own_run=False: dict(bridge))
    monkeypatch.setattr(mcp_inject.shutil, "which", lambda name: "C:/node/node.exe")
    monkeypatch.setattr(mcp_inject.os, "name", "nt")

    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP_SLOT", raising=False)
    assert mcp_inject.build_uefn_mcp_servers(settings=object())["uefn"]["command"].endswith("node.exe")

    monkeypatch.setenv("UEFN_DUCKY_SHARED_MCP_SLOT", "2")
    agents = [mcp_inject.build_uefn_mcp_servers(settings=object()) for _ in range(6)]
    commands = [server["command"] for servers in agents for server in servers.values()]
    assert commands == [bridge["command"]] * 6  # one process per agent: the bridge itself


def test_a_windowless_bridge_is_never_wrapped_in_node(monkeypatch, tmp_path) -> None:
    """Every chat flashed a console: Ducky-Backend.exe (a GUI EXE) ran behind node.exe (a console EXE)."""
    from backend.agent.coding_agents import mcp_inject

    def exe(subsystem: int) -> str:
        data = bytearray(512)
        data[0x3C:0x40] = (0x80).to_bytes(4, "little")
        data[0x80:0x84] = b"PE\0\0"
        data[0x80 + 92:0x80 + 94] = subsystem.to_bytes(2, "little")
        path = tmp_path / f"{subsystem}.exe"
        path.write_bytes(bytes(data))
        return str(path)

    monkeypatch.setattr(mcp_inject.shutil, "which", lambda name: "C:/node/node.exe")
    monkeypatch.setattr(mcp_inject.os, "name", "nt")
    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP_SLOT", raising=False)
    gui = {"type": "stdio", "command": exe(2), "args": ["mcp"], "env": {}}
    assert mcp_inject._windows_hidden_bridge_block(dict(gui)) == gui
    console = {"type": "stdio", "command": exe(3), "args": ["mcp"], "env": {}}
    assert mcp_inject._windows_hidden_bridge_block(console)["command"] == "C:/node/node.exe"


def _run_config(monkeypatch, tmp_path: Path) -> dict:
    """The config a Claude Code run writes with ``tmp_path`` as Ducky's data folder."""
    bridge = {"type": "stdio", "command": "C:/D/Ducky-Backend.exe", "args": ["mcp"], "env": {}}
    monkeypatch.setattr(mcp_inject, "build_uefn_server_block", lambda _s, own_run=False: dict(bridge))
    monkeypatch.setattr(mcp_inject, "default_app_data_dir", lambda: tmp_path)
    monkeypatch.setattr(mcp_inject.shutil, "which", lambda *_: None)
    ctx = RunContext(run_id="run-a", conv_id="chat-a", coding_agent="claude_code")
    path = mcp_inject.write_uefn_mcp_config(conv_id="chat-a", settings=object(), identity=ctx)
    return json.loads(path.read_text(encoding="utf-8"))["mcpServers"]["uefn"]


def _stub_app(tmp_path: Path, answer: dict, damaged: bool = False) -> tuple[list, object]:
    """A stand-in for the app's ``/mcp/run`` behind a ``rust_mcp.json``; what it was asked.
    ``damaged``: as an antivirus that scans local traffic (AVG) hands the answer on."""
    import threading
    from http.server import BaseHTTPRequestHandler, HTTPServer

    asked: list = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802 - http.server's name
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            asked.append((self.path, self.headers.get("x-ducky-mcp-token"), body))
            data = json.dumps(answer).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            if damaged:
                self.send_header("Transfer-Encoding", "chunked")  # the body stays unchunked
            else:
                self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_address[1]}/mcp"
    (tmp_path / "rust_mcp.json").write_text(json.dumps({"url": url, "token": "tok", "pid": 1}), encoding="utf-8")
    return asked, server


def test_a_run_writes_the_apps_http_block_in_place_of_the_relay(monkeypatch, tmp_path: Path) -> None:
    block = {"type": "http", "url": "http://127.0.0.1:4399/mcp/r-1", "headers": {"Authorization": "Bearer b"}}
    asked, server = _stub_app(tmp_path, {"block": block})
    try:
        assert _run_config(monkeypatch, tmp_path) == block
    finally:
        server.shutdown()
        server.server_close()
    path, token, body = asked[0]
    assert (path, token) == ("/mcp/run", "tok")
    # The app judges the stamped block: the run and the agent ride on its env.
    assert body["uefn"]["env"]["DUCKY_RUN_ID"] == "run-a"
    assert body["uefn"]["env"]["DUCKY_CODING_AGENT"] == "claude_code"


def test_a_run_keeps_the_relay_when_the_app_cannot_give_http(monkeypatch, tmp_path: Path) -> None:
    # No rust_mcp.json.
    assert _run_config(monkeypatch, tmp_path)["command"] == "C:/D/Ducky-Backend.exe"
    # The app says no (an agent it keeps on stdio).
    _, server = _stub_app(tmp_path, {"block": None})
    try:
        assert _run_config(monkeypatch, tmp_path)["command"] == "C:/D/Ducky-Backend.exe"
    finally:
        server.shutdown()
        server.server_close()
    # The app is gone: the connection is refused.
    assert _run_config(monkeypatch, tmp_path)["command"] == "C:/D/Ducky-Backend.exe"


def test_a_run_keeps_the_relay_when_an_antivirus_damages_the_answer(monkeypatch, tmp_path: Path) -> None:
    block = {"type": "http", "url": "http://127.0.0.1:4399/mcp/r-1", "headers": {"Authorization": "Bearer b"}}
    asked, server = _stub_app(tmp_path, {"block": block}, damaged=True)
    try:
        assert _run_config(monkeypatch, tmp_path)["command"] == "C:/D/Ducky-Backend.exe"
    finally:
        server.shutdown()
        server.server_close()
    assert len(asked) == 1  # the app answered: it is the answer that can't be read


def test_bridge_adapter_imports_no_backend_or_engines() -> None:
    import subprocess
    import sys

    app_root = Path(__file__).resolve().parents[3]
    probe = (
        "import sys, frontend.shared_mcp_adapter as a\n"
        "heavy = sorted(m for m in sys.modules if m.split('.')[0] in "
        "('backend', 'mcp', 'fastmcp', 'pydantic', 'starlette', 'uvicorn'))\n"
        "print(','.join(heavy))\n"
    )
    out = subprocess.run([sys.executable, "-I", "-c", f"import sys; sys.path.insert(0, {str(app_root)!r})\n" + probe],
                         capture_output=True, text=True, timeout=60, cwd=str(app_root))
    assert out.returncode == 0, out.stderr
    assert out.stdout.strip() == ""
