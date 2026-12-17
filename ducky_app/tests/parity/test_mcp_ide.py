"""The IDE setup panel methods, Python's (``panel_api_project.apply_ide`` / ``test_ide`` /
``get_ide_statuses`` and ``frontend.merge`` / ``codex_mcp`` / ``opencode_mcp``) and Rust's
(``src/mcp/ide.rs``).

Every IDE config here is in a temp folder (USERPROFILE, APPDATA and OPENCODE_CONFIG_DIR
point at it): never the person's real Cursor, Claude, Codex or OpenCode config.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

from .parity_harness import RustBackend, backend_exe

CONFIGS = {
    "cursor": Path(".cursor/mcp.json"),
    "claude": Path("Roaming/Claude/claude_desktop_config.json"),
    "codex": Path(".codex/config.toml"),
    "opencode": Path("opencode/opencode.json"),
}
SEEDS = {
    "cursor": '{"mcpServers": {"other": {"command": "x"}}, "keep": 1}',
    "claude": "",
    "codex": 'model = "o3"\n\n[mcp_servers.uefn]\ncommand = "old"\n\n[other]\nx = 1\n',
    "opencode": '{"theme": "dark", "mcp": {"mine": {"type": "local", "command": ["m"]}}}',
}


@pytest.fixture
def homes(monkeypatch, tmp_path):
    rust_home, py_home = tmp_path / "rust", tmp_path / "python"
    for home in (rust_home, py_home):
        for kind, rel in CONFIGS.items():
            (home / rel).parent.mkdir(parents=True, exist_ok=True)
            if SEEDS[kind]:
                (home / rel).write_text(SEEDS[kind], encoding="utf-8")
    monkeypatch.setenv("USERPROFILE", str(rust_home))
    monkeypatch.setenv("HOME", str(rust_home))
    monkeypatch.setenv("APPDATA", str(rust_home / "Roaming"))
    monkeypatch.setenv("OPENCODE_CONFIG_DIR", str(rust_home / "opencode"))
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path / "appdata"))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    return rust_home, py_home


@pytest.fixture
def rust(homes):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    backend = RustBackend(exe)
    yield backend
    backend.close()


def _rust_block(kind: str, path: Path) -> dict:
    """The `uefn` block Rust wrote, as `build_uefn_server_block` would hand it over."""
    if kind == "codex":
        import tomllib

        row = tomllib.loads(path.read_text(encoding="utf-8"))["mcp_servers"]["uefn"]
        return {"type": "stdio", "command": row["command"], "args": row["args"], "env": row.get("env", {})}
    data = json.loads(path.read_text(encoding="utf-8"))
    if kind == "opencode":
        row = data["mcp"]["uefn"]
        return {"type": "stdio", "command": row["command"][0], "args": row["command"][1:], "env": row["environment"]}
    return data["mcpServers"]["uefn"]


@pytest.mark.parametrize("kind", list(CONFIGS))
def test_apply_writes_what_python_writes(rust, homes, kind) -> None:
    from frontend.codex_mcp import codex_block_matches, merge_codex_config
    from frontend.merge import merge_uefn_into_config, uefn_block_matches
    from frontend.opencode_mcp import merge_opencode_config, opencode_block_matches

    rust_home, py_home = homes
    status, reply = rust.call("apply_ide", kind)
    assert status == 200 and reply["ok"], reply
    rust_path, py_path = rust_home / CONFIGS[kind], py_home / CONFIGS[kind]
    assert reply["result"] == f"Applied → {rust_path}"
    block = _rust_block(kind, rust_path)
    # IDE configs start Ducky-Backend.exe mcp, as Python's build_uefn_server_block writes.
    assert block["args"][:1] == ["mcp"] and block["env"]["UEFN_DUCKY_PORT"]
    merge, matches = {
        "codex": (merge_codex_config, codex_block_matches),
        "opencode": (merge_opencode_config, opencode_block_matches),
    }.get(kind, (lambda p, b: merge_uefn_into_config(p, b, dry_run=False), uefn_block_matches))
    merge(py_path, block)
    assert rust_path.read_text(encoding="utf-8") == py_path.read_text(encoding="utf-8")
    assert matches(rust_path, block)[0]


def test_statuses_say_what_python_says(rust, homes) -> None:
    from frontend.codex_mcp import codex_block_matches
    from frontend.merge import uefn_block_matches

    rust_home, _ = homes
    status, reply = rust.call("get_ide_statuses")
    assert status == 200 and reply["ok"], reply
    statuses = reply["result"]
    assert sorted(statuses) == ["antigravity", "claude", "codex", "cursor"]
    assert statuses["claude"] == {"ok": False, "detail": f"Config not found: {rust_home / CONFIGS['claude']}"}
    assert statuses["cursor"] == {"ok": False, "detail": "uefn MCP server not configured"}
    rust.call("apply_ide", "cursor")
    rust.call("apply_ide", "codex")
    statuses = rust.call("get_ide_statuses")[1]["result"]
    assert statuses["cursor"] == {"ok": True, "detail": "Up to date"}
    assert statuses["codex"] == {"ok": True, "detail": "Up to date"}
    for kind, check in (("cursor", uefn_block_matches), ("codex", codex_block_matches)):
        path = rust_home / CONFIGS[kind]
        assert check(path, _rust_block(kind, path)) == (True, "Up to date")


AUTO = {**CONFIGS, "antigravity": Path(".gemini/antigravity/mcp_config.json")}
del AUTO["opencode"]  # only when its Store gateway registers the hookup


def test_ship_repoints_each_ide_and_leaves_an_unhooked_codex_alone(rust, homes, monkeypatch) -> None:
    """``ship_newest``'s IDE step: Rust's ``ide::repoint_ides`` against Python's
    ``apply_all_ide_bridges(auto=True)`` with the same bridge block."""
    from frontend import ide_apply

    rust_home, py_home = homes
    for home in (rust_home, py_home):
        (home / AUTO["antigravity"]).parent.mkdir(parents=True, exist_ok=True)
    block: dict = {}
    monkeypatch.setattr(ide_apply, "path_for_ide", lambda kind, _override="": py_home / AUTO[kind.value])
    monkeypatch.setattr(ide_apply, "build_uefn_server_block", lambda _s: block)
    monkeypatch.setattr(ide_apply, "sync_skill_for_ide", lambda _p: [])
    monkeypatch.setattr(ide_apply, "_active_ide_kinds", lambda: ide_apply.ALL_IDES)

    def ship() -> list[str]:
        status, reply = rust.request("/__rs/mcp/repoint", {})
        assert status == 200, reply
        block.update(_rust_block("cursor", rust_home / AUTO["cursor"]))
        ide_apply.apply_all_ide_bridges()
        for kind, rel in AUTO.items():
            assert (rust_home / rel).read_text(encoding="utf-8") == (py_home / rel).read_text(encoding="utf-8"), kind
        return reply

    def seed_codex(text: str) -> None:
        for home in (rust_home, py_home):
            (home / AUTO["codex"]).write_text(text, encoding="utf-8")

    # The seeded Codex has a person's own `uefn` table and no Apply mark: never touched.
    assert ship() == ["cursor", "claude", "antigravity"]
    assert (rust_home / AUTO["codex"]).read_text(encoding="utf-8") == SEEDS["codex"]
    assert json.loads((rust_home / AUTO["cursor"]).read_text(encoding="utf-8"))["mcpServers"]["other"] == {"command": "x"}
    assert ship() == []  # all up to date: nothing rewritten
    # A block older Ducky wrote unasked is taken out; the person's settings stay.
    seed_codex('model = "o3"\n\n[mcp_servers.uefn]\ncommand = "C:/Apps/UEFN-Ducky.exe"\n')
    assert ship() == ["codex"]
    assert (rust_home / AUTO["codex"]).read_text(encoding="utf-8") == 'model = "o3"\n'
    # Hooked up by the person and out of date: re-pointed.
    seed_codex('# BEGIN UEFN-DUCKY\n# Added by Ducky Settings > Apply\n[mcp_servers.uefn]\ncommand = "old"\n# END UEFN-DUCKY\n')
    assert ship() == ["codex"]
    assert ship() == []


def test_an_unknown_ide_is_refused(rust) -> None:
    status, reply = rust.call("apply_ide", "vim")
    assert reply["ok"] is False and "'vim' is not a valid IdeKind" in reply["error"]


def test_the_probe_reads_a_stand_in_bridge(rust, tmp_path) -> None:
    """test_ide starts the configured bridge; here a stand-in script answers initialize."""
    from frontend.stdio_probe import probe_stdio_mcp

    script = tmp_path / "fake_bridge.py"
    script.write_text(
        "import sys, json\n"
        "msg = json.loads(sys.stdin.readline())\n"
        "print(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': {}}), flush=True)\n",
        encoding="utf-8",
    )
    python = sys.executable  # PATH's `python` may be the Store alias, which prints nothing
    assert probe_stdio_mcp(python, [str(script)]) == (True, "initialize OK")
    status, reply = rust.request("/__rs/mcp/ide_probe", {"command": python, "args": [str(script)]})
    assert status == 200 and reply == {"ok": True, "detail": "initialize OK"}


def test_the_probe_opens_no_console_window(monkeypatch) -> None:
    """Like Rust's probe_stdio: a windowed Ducky must not flash a console for the bridge."""
    import subprocess

    from frontend import stdio_probe

    seen: dict = {}

    def refuse(*args, **kwargs):
        seen.update(kwargs)
        raise OSError("stop here")

    monkeypatch.setattr(stdio_probe.subprocess, "Popen", refuse)
    assert stdio_probe.probe_stdio_mcp("npx", ["x"])[0] is False
    assert seen["creationflags"] == getattr(subprocess, "CREATE_NO_WINDOW", 0)
