"""Build the mcpServers.uefn JSON object (whole replacement)."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

from frontend.bundle_root import is_packaged_runtime
from frontend.settings import UEFN_LISTENER_PORT, PanelSettings

# Windows MCP clients that declare an explicit ``env`` block for a stdio server
# typically REPLACE the child process's environment instead of merging it with
# the parent's. A frozen PyInstaller exe cannot boot without these — no
# SystemRoot/TEMP means the Python runtime/DLL loader fails before it can even
# open its stdio pipes, so the client just sees an instant CONNECTION_CLOSED.
_REQUIRED_ENV_KEYS = (
    "SystemRoot",
    "windir",
    "TEMP",
    "TMP",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    "ComSpec",
    "PATHEXT",
    "PATH",
)


def _base_os_env() -> dict[str, str]:
    """Essential Windows env vars, read from this (healthy) process's own env."""
    out: dict[str, str] = {}
    for key in _REQUIRED_ENV_KEYS:
        val = os.environ.get(key, "")
        if val:
            out[key] = val
    return out

IS_MAC = sys.platform == "darwin"

VERSIONED_EXE_RE = re.compile(
    r"^UEFN-Ducky-(\d+)\.(\d+)\.(\d+)\.exe$",
    re.IGNORECASE,
)


def repo_root() -> Path:
    return Path(__file__).resolve().parent.parent


def _versioned_exe_key(path: Path) -> tuple[int, int, int]:
    # One-file put the version in the file name (UEFN-Ducky-1.2.3.exe); one-dir
    # puts it on the folder (UEFN-Ducky-1.2.3/UEFN-Ducky.exe). Try both.
    for name in (path.name, f"{path.parent.name}.exe"):
        m = VERSIONED_EXE_RE.match(name)
        if m:
            return int(m.group(1)), int(m.group(2)), int(m.group(3))
    return (0, 0, 0)


def latest_built_exe() -> Path | None:
    """Newest built panel EXE (dev Apply when not running the frozen panel).

    One-dir builds write ``dist/UEFN-Ducky-x.y.z/UEFN-Ducky.exe``; the older
    one-file builds wrote ``dist/UEFN-Ducky-x.y.z.exe``. Both are accepted so a
    half-cleaned dist/ still resolves.
    """
    dist = repo_root() / "dist"
    if not dist.is_dir():
        return None
    candidates = [
        p for p in dist.glob("UEFN-Ducky-*.exe") if p.is_file() and ".pending." not in p.name.lower()
    ]
    for folder in dist.glob("UEFN-Ducky-*"):
        inner = folder / "UEFN-Ducky.exe"
        if folder.is_dir() and inner.is_file():
            candidates.append(inner)
    if not candidates:
        for fallback in (dist / "UEFN-Ducky.exe", dist / "UEFN-Ducky" / "UEFN-Ducky.exe"):
            if fallback.is_file():
                return fallback
        return None
    return max(candidates, key=_versioned_exe_key)


def bridge_exe_for(app_exe: Path) -> Path | None:
    """The ``…-Bridge.exe`` beside *app_exe*, when this is a one-dir build.

    IDE MCP configs point at this instead of the app binary so the worker the IDE
    spawns reports its own name in Task Manager rather than being another row
    identical to the app.
    """
    candidate = app_exe.with_name(f"{app_exe.stem}-Bridge{app_exe.suffix}")
    return candidate if candidate.is_file() else None


def resolve_bridge_command(own_run: bool = False) -> str:
    """
    Path written into IDE MCP configs.

    Packaged: ``sys.executable`` — whatever file you launched or renamed — except
    that a one-dir build ships a sibling ``UEFN-Ducky-Bridge.exe`` and IDEs are
    pointed at that. It runs the same code; the only difference is its own
    VERSIONINFO, so the worker an IDE spawns is identifiable in Task Manager
    instead of being a second row named exactly like the app.

    Dev: newest built exe in ``dist/``, else ``python`` + launcher.py.

    ``own_run``: the config is for one of this app's own agent turns, which end before this
    version folder can be cleaned up. Those start the running version's Bridge directly: the
    started EXE's Bridge only hands off to it, two processes for every turn's tool server.
    """
    if is_packaged_runtime():
        from frontend.app_versions import stable_dir, stable_exe

        here = Path(sys.executable).resolve()
        # UEFN Ducky.app: IDEs get Contents/MacOS/UEFN-Ducky-Bridge by absolute path. The
        # updater swaps the whole .app in place, so that path holds across updates.
        if IS_MAC and here.parent.name == "MacOS":
            return str(bridge_exe_for(here) or here)
        try:
            in_app_folder = here.parent == stable_dir().resolve()
        except OSError:
            in_app_folder = False
        # versions\app keeps its path across updates (like VS Code's install folder), and
        # the installed EXE's own bridge may be a version too old to find it.
        if own_run or in_app_folder:
            bridge = bridge_exe_for(here)
            if bridge is not None:
                return str(bridge)

        # The started EXE, never a version folder Ducky downloaded (those get cleaned up).
        running = stable_exe().resolve()
        return str(bridge_exe_for(running) or running)
    built = latest_built_exe()
    if built is not None:
        built = built.resolve()
        return str(bridge_exe_for(built) or built)
    entry = Path(__file__).resolve().parent / "launcher.py"
    if not entry.is_file():
        raise ValueError(f"frontend/launcher.py not found: {entry}")
    return sys.executable


def shared_mcp_enabled(settings: PanelSettings | None = None) -> bool:
    from backend.bridge.shared_mcp import enabled

    return enabled(settings)


def resolve_bridge_args(settings: PanelSettings) -> list[str]:
    port_args = ["--port", str(UEFN_LISTENER_PORT)]
    # Flag-on: same exe, but ``--adapter`` relays to the one shared daemon instead
    # of loading FastMCP per IDE. Falls back to dedicated in-process when no daemon.
    if shared_mcp_enabled(settings):
        port_args = port_args + ["--adapter"]
    if is_packaged_runtime() or latest_built_exe() is not None:
        return ["bridge"] + port_args
    entry = Path(__file__).resolve().parent / "launcher.py"
    return [str(entry), "bridge"] + port_args


def _python_runs_agents(settings: PanelSettings) -> bool:
    """The escape hatch back to Python (``DUCKY_AGENT_RUNNER=python`` or the ``agent_runner``
    setting): its agents keep the Python bridge as their tool server too."""
    named = os.environ.get("DUCKY_AGENT_RUNNER", "") or str(getattr(settings, "agent_runner", "") or "")
    return named.strip().lower() == "python"


def rust_mcp_command(settings: PanelSettings) -> str | None:
    """``Ducky-Backend`` (it serves ``mcp`` on stdio), where this install has it and Rust
    runs the agents; else None and the bridge stays."""
    if _python_runs_agents(settings):
        return None
    from backend.store.db import rust_migrator

    exe = rust_migrator()
    return str(exe) if exe is not None else None


def build_uefn_server_block(settings: PanelSettings, own_run: bool = False) -> dict:
    """Return dict suitable for mcpServers['uefn'] (stdio). ``own_run``: see resolve_bridge_command.
    An own run's tool server is ``Ducky-Backend mcp`` where this install has it.
    ponytail: IDE configs (not own runs) keep the bridge until `mcp/ide.rs` writes the same."""
    env = _base_os_env()
    env["UEFN_DUCKY_PORT"] = str(UEFN_LISTENER_PORT)
    for key in ("UEFN_VSCODE_WORKSPACE_FOLDERS", "UEFN_DUCKY_PROJECT_ROOT"):
        val = os.environ.get(key, "")
        if val:
            env[key] = val
    root = (getattr(settings, "uefn_project_root", "") or "").strip()
    if root and not env.get("UEFN_DUCKY_PROJECT_ROOT"):
        env["UEFN_DUCKY_PROJECT_ROOT"] = root
    rust = rust_mcp_command(settings) if own_run else None
    if rust is not None:
        return {"type": "stdio", "command": rust, "args": ["mcp"], "env": env}
    return {
        "type": "stdio",
        "command": resolve_bridge_command(own_run),
        "args": resolve_bridge_args(settings),
        "env": env,
    }
