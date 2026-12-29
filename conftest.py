"""Make `py -m pytest` work from the repo root, and keep tests off the real AppData.

Tests import ``frontend`` / ``backend`` directly (the same layout the frozen exe
and ``cd ducky_app && py -m frontend`` use), so the ``ducky_app`` directory must
be on ``sys.path``.

Isolation (ADR 0003 test plan, rule 4): every test session runs with
``LOCALAPPDATA`` / ``APPDATA`` pointed at a temp dir, so stores that resolve
``frontend.app_paths.resolve_app_data_dir()`` (settings, chats, ledger, file
history, memory, the database) land there. A guard fails the session if the
developer's real ``%LOCALAPPDATA%/UEFN-Ducky`` changed while tests ran; before
this fixture existed, 196 ``tmp*`` chat folders had leaked into it.

Set ``DUCKY_TESTS_REAL_APPDATA=1`` to opt out (some manual smoke checks want it).

Tests never reach the running Ducky or UEFN (no opt-out): every test process
forwards UI events, runs and messages to the panel at 127.0.0.1:4199, and talks to
the UEFN editor listener at :4200, so a test session filled the owner's activity
panel with fixture workflow runs. The session gets its own unused port before any
app import, and connections to the live ports are refused even where a module
cached the port first (a runner that imported the app before pytest).
"""

from __future__ import annotations

import errno
import os
import socket
import sys
import shutil
import tempfile
from pathlib import Path

_LIVE_PORTS = (4199, 4200)  # the Ducky window's panel server, the UEFN editor listener
_LOOPBACK = ("127.0.0.1", "localhost", "::1", "0.0.0.0", "::")

while True:
    with socket.socket() as _panel_probe:
        _panel_probe.bind(("127.0.0.1", 0))
        _panel_test_port = _panel_probe.getsockname()[1]
    if _panel_test_port not in (*_LIVE_PORTS, 65535):
        break
os.environ["UEFN_DUCKY_PANEL_PORT"] = str(_panel_test_port + 1)  # panel server = port - 1
# Skill search indexes in a background thread; tests index explicitly (backend/search/indexer.py).
os.environ.setdefault("DUCKY_SEARCH_AUTOINDEX", "0")
os.environ["UEFN_DUCKY_PORT"] = str(_panel_test_port)  # bridge's listener default
# A suite run from a Ducky terminal inherits the running app's version hand-off
# (its started EXE, the version it was switched from); tests describe their own.
for _key in ("UEFN_DUCKY_LAUNCHER_EXE", "UEFN_DUCKY_SWITCHED_FROM"):
    os.environ.pop(_key, None)


def _refuse_live_address(address: object) -> None:
    if (isinstance(address, tuple) and len(address) >= 2
            and str(address[0]).lower() in _LOOPBACK and address[1] in _LIVE_PORTS):
        raise ConnectionRefusedError(
            errno.ECONNREFUSED, f"tests never connect to the running Ducky or UEFN (port {address[1]})"
        )


_socket_connect = socket.socket.connect
_socket_connect_ex = socket.socket.connect_ex


def _guarded_connect(self: socket.socket, address: object) -> None:
    _refuse_live_address(address)
    return _socket_connect(self, address)


def _guarded_connect_ex(self: socket.socket, address: object) -> int:
    try:
        _refuse_live_address(address)
    except ConnectionRefusedError:
        return getattr(errno, "WSAECONNREFUSED", errno.ECONNREFUSED)
    return _socket_connect_ex(self, address)


socket.socket.connect = _guarded_connect  # type: ignore[method-assign]
socket.socket.connect_ex = _guarded_connect_ex  # type: ignore[method-assign]

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parent / "ducky_app"))

_REAL_LOCAL = os.environ.get("LOCALAPPDATA") or ""
_REAL_ROAMING = os.environ.get("APPDATA") or ""
_OPT_OUT = os.environ.get("DUCKY_TESTS_REAL_APPDATA") == "1"
_REAL_XDG_DATA = os.environ.get("XDG_DATA_HOME") or ""


def _real_app_root() -> Path | None:
    """The developer's real UEFN-Ducky data folder (what ``app_paths`` resolves outside tests)."""
    if sys.platform.startswith("linux"):
        base = Path(_REAL_XDG_DATA) if os.path.isabs(_REAL_XDG_DATA) else Path.home() / ".local" / "share"
        return base / "UEFN-Ducky"
    return Path(_REAL_LOCAL) / "UEFN-Ducky" if _REAL_LOCAL else None


def _xdg_env(root: Path) -> dict[str, str]:
    """Linux ``app_paths`` reads XDG, not LOCALAPPDATA: point data at the same root (so
    ``<root>/UEFN-Ducky`` is the app folder on both OSes), config and cache beneath it.
    Unused on Windows."""
    return {
        "XDG_DATA_HOME": str(root),
        "XDG_CONFIG_HOME": str(root / ".config"),
        "XDG_CACHE_HOME": str(root / ".cache"),
    }


# Areas the *running* app rewrites on its own timers (backups of every save,
# perf reports every 15 s, coding-agent temp configs, model refresh). A leak
# from a test lands in the stores that matter: chats, changesets, file_history,
# memory, settings, plugins, skill packs, plan templates.
_APP_NOISE_DIRS = {
    "backups", "perf", "coding_agents", "tool_captures", "workspace", "listener",
    "verse-lsp", "browser_logins", "browser_extensions", "webview2_browser", "uefn_plugin_cache", "verse_diagnostics",
    "asset_previews", "mesh_previews", "translation_cache", "snapshots", "scratch",
}
_APP_NOISE_FILES = {
    "activity.jsonl", "errors.jsonl", "panel.log", "panel.pid", "ship_stamp.json",
    "models_cache.json", "mcp_command_manifest.json", "provider_usage.jsonl",
    "verse_error_stats.jsonl", "ui_crashes.jsonl", "agent_crashes.jsonl",
    "uefn_plugin_load_errors.jsonl", "ducky.db-wal", "ducky.db-shm",
    "workspace_dock.json", "window_bounds.json",
}


# With the panel open, the running Ducky (its agents, sandboxes, terminals, browser
# profile, workflow runs, live database) rewrites AppData all through a suite. Nov 2026:
# skipping its folders one by one failed three release runs in a row, each on a folder
# nobody had listed yet. So with the panel open the guard watches only the stores a
# leaking test lands in (and that the idle app leaves alone): memory, plugins, skill
# packs, templates and the settings files. Without the panel it watches everything.
_LEAK_STORE_DIRS = frozenset({
    "memory", "file_history", "changesets", "plan_templates", "skill_packs", "uefn_plugins",
    "ai_plugins", "mcp_plugins", "verse_templates", "automation_templates", "duckies", "sounds",
    "uefn_plugin_prefs", "tasks",
})
_LEAK_STORE_FILES = frozenset({
    "panel_settings.json", "config.json", "mcp.json", "credentials.dat", "recent_projects.json",
})


def _panel_is_running(real: Path) -> bool:
    if not real.is_dir():
        return False  # no Ducky AppData: nothing to guard, and no reason to touch the live port
    try:
        pid = int((real / "panel.pid").read_text().strip())
        from frontend.open_files import panel_process_alive

        if panel_process_alive(pid):
            return True
    except Exception:
        pass
    # A restart or launcher hand-off can leave the live panel without panel.pid
    # (Nov 2026: the guard then flagged its crash/, ducky.db and webview writes).
    # Something listening on the panel port is the live app too.
    with socket.socket() as probe:
        probe.settimeout(1.0)
        try:
            _socket_connect(probe, ("127.0.0.1", _LIVE_PORTS[0]))
            return True
        except OSError:
            return False


def _tree_signature(root: Path, live_panel: bool = False) -> dict[str, tuple[int, int]]:
    """(size, mtime_ns) per file under *root*, minus the app's own background noise
    (and, with the panel running, minus what the live app rewrites on its own)."""
    sig: dict[str, tuple[int, int]] = {}
    if not root.is_dir():
        return sig
    for dirpath, dirnames, filenames in os.walk(root):
        rel_dir = Path(dirpath).relative_to(root)
        top = rel_dir.parts[0] if rel_dir.parts else ""
        if top in _APP_NOISE_DIRS or (live_panel and top and top not in _LEAK_STORE_DIRS):
            dirnames[:] = []
            continue
        if rel_dir.parts[:2] == ("uefn_plugins", ".loading"):
            # Plugin-load markers come only from the running app's processes
            # (crash_guard writes them when is_app()); a test never does.
            dirnames[:] = []
            continue
        if live_panel and (rel_dir.name == "__pycache__" or rel_dir.parts[:2] == ("ai_plugins", ".releases")):
            # The live app's plugin host compiles plugin bytecode, and its plugin release
            # workflow runs record their locks in ai_plugins/.releases (start_release_run).
            dirnames[:] = []
            continue
        for name in filenames:
            if name in _APP_NOISE_FILES or ".bak." in name or name.endswith(".tmp"):
                continue
            if live_panel and not top and name not in _LEAK_STORE_FILES:
                continue
            p = Path(dirpath) / name
            try:
                st = p.stat()
            except OSError:
                continue
            sig[str(p.relative_to(root))] = (st.st_size, st.st_mtime_ns)
    return sig


def _drop_store_updates(real: Path, changed: list[str]) -> list[str]:
    """The live panel auto-updates Store plugins mid-run. A plugin folder whose record
    changed and now carries a valid Store signature was such an update (a test can't
    sign one), so its paths are not a leak."""
    sig_name = os.path.join("uefn_plugins", "{}", ".ducky-sig.json")
    try:
        from backend.uefn_plugins.signing import store_signed_slugs

        signed = store_signed_slugs(real / "uefn_plugins")
    except Exception:
        return changed
    updated = {s for s in signed if sig_name.format(s) in changed}

    def store_update(path: str) -> bool:
        parts = Path(path).parts
        if len(parts) > 2 and parts[:2] == ("uefn_plugins", ".compiled_quarantine"):
            # The live panel's Store install parks a signed plugin's mapped .pyd here
            # (release_locked_compiled_backends), even when the reinstall leaves the
            # plugin folder's own files unchanged; a test's unsigned plugin isn't excused.
            return parts[2] in signed
        return len(parts) > 1 and parts[0] == "uefn_plugins" and parts[1] in updated

    return [p for p in changed if not store_update(p)]


def _ai_plugin_versions(real: Path) -> dict[str, str]:
    """plugin.json version per ai_plugins/<slug> draft folder."""
    import json

    out: dict[str, str] = {}
    for manifest in (real / "ai_plugins").glob("*/plugin.json"):
        try:
            out[manifest.parent.name] = str(json.loads(manifest.read_text(encoding="utf-8")).get("version") or "")
        except (OSError, ValueError, AttributeError):
            continue
    return out


def _drop_ai_plugin_releases(real: Path, before: dict[str, str], changed: list[str]) -> list[str]:
    """An agent in the live panel releasing its AI plugin rewrites that plugin's
    ai_plugins/<slug> draft (code, bytecode) mid-run. A draft that existed before the
    run and now carries a new plugin.json version was such a release; a test's fixture
    plugin is new to the real AppData, so it still fails the run."""
    after = _ai_plugin_versions(real)
    released = {s for s, v in before.items() if s in after and after[s] != v}

    def release(path: str) -> bool:
        parts = Path(path).parts
        return len(parts) > 1 and parts[0] == "ai_plugins" and parts[1] in released

    return [p for p in changed if not release(p)]


def pytest_configure(config: pytest.Config) -> None:
    if _OPT_OUT:
        return
    # A suite launched by a coding agent must not inherit that live chat's
    # identity, question gate or journal attribution. Tests bind their own IDs.
    from backend.workspace.identity import RunContext

    for key in RunContext().to_env():
        os.environ.pop(key, None)
    root = Path(tempfile.mkdtemp(prefix="ducky-tests-appdata-"))
    (root / "Roaming").mkdir()
    os.environ["LOCALAPPDATA"] = str(root)
    os.environ["APPDATA"] = str(root / "Roaming")
    os.environ.update(_xdg_env(root))
    os.environ["DUCKY_TESTS_ISOLATED_APPDATA"] = str(root)
    config._ducky_isolated_root = root  # type: ignore[attr-defined]
    real = _real_app_root()
    config._ducky_real_root = real  # type: ignore[attr-defined]
    live = bool(real) and _panel_is_running(real)
    config._ducky_live_panel = live  # type: ignore[attr-defined]
    config._ducky_real_sig = _tree_signature(real, live) if real else {}  # type: ignore[attr-defined]
    config._ducky_ai_versions = _ai_plugin_versions(real) if real and live else {}  # type: ignore[attr-defined]


def pytest_sessionfinish(session: pytest.Session, exitstatus: int) -> None:
    config = session.config
    real: Path | None = getattr(config, "_ducky_real_root", None)
    if _OPT_OUT or real is None:
        return
    before: dict = getattr(config, "_ducky_real_sig", {})
    live = bool(getattr(config, "_ducky_live_panel", False))
    after = _tree_signature(real, live)
    changed = sorted(k for k in set(before) | set(after) if before.get(k) != after.get(k))
    if changed and live:
        changed = _drop_store_updates(real, changed)
        changed = _drop_ai_plugin_releases(real, getattr(config, "_ducky_ai_versions", {}), changed)
    if changed:
        rep = session.config.pluginmanager.get_plugin("terminalreporter")
        msg = (
            f"the real AppData changed during the run ({real}); {len(changed)} paths, e.g. "
            + ", ".join(changed[:5])
        )
        # The live panel's own writes are already left out above, so what is left is
        # a leak: it fails the run with the reason, never just a printed warning.
        if rep is not None:
            rep.write_line("REAL APPDATA GUARD: tests wrote into the real AppData. " + msg, red=True)
        session.exitstatus = 3  # surfaced as an exit-code failure in CI


def pytest_unconfigure(config: pytest.Config) -> None:
    """Remove this run's isolated AppData, and any a crashed run left behind.

    pytest_configure mkdtemp's a root per session; without this every test run
    ever executed stays in %TEMP% forever.
    """
    if _OPT_OUT:
        return
    root: Path | None = getattr(config, "_ducky_isolated_root", None)
    if root is not None:
        shutil.rmtree(root, ignore_errors=True)
    try:
        sys.path.insert(0, str(Path(__file__).parent / "ducky_app"))
        from frontend.temp_cleanup import sweep_stale_temp_dirs

        sweep_stale_temp_dirs("ducky-tests-appdata-", min_age_s=3600.0, budget_s=5.0)
    except Exception:
        pass


def _reset_store_memos() -> None:
    """Drop per-process caches keyed by the database path (connections, the
    settings snapshot, the importer memo) so a test never sees a sibling's rows."""
    try:
        from backend.store import db

        db.reset_for_tests()
    except Exception:
        return
    try:
        from backend.store.repos import settings as settings_repo

        settings_repo.reset_for_tests()
    except Exception:
        pass
    try:
        from backend.store.importers import phase1

        phase1.reset_for_tests()
    except Exception:
        pass
    try:
        from backend.search import indexer, query

        indexer.reset_for_tests()
        query.reset_for_tests()
    except Exception:
        pass


@pytest.fixture(autouse=True)
def _appdata_per_test(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    """Every test gets its own AppData root, so the database (and every file
    store) starts empty. The session-wide root from pytest_configure still
    covers import-time code."""
    if _OPT_OUT:
        yield
        return
    root = tmp_path / ".ducky-appdata"
    (root / "Roaming").mkdir(parents=True, exist_ok=True)
    monkeypatch.setenv("LOCALAPPDATA", str(root))
    monkeypatch.setenv("APPDATA", str(root / "Roaming"))
    for key, value in _xdg_env(root).items():
        monkeypatch.setenv(key, value)
    # Island discovery scans Documents/Fortnite Projects and the boot deploy writes into
    # every island it finds: tests get an empty Documents, never the person's islands.
    monkeypatch.setenv("UEFN_DUCKY_DOCUMENTS_DIR", str(tmp_path / ".ducky-documents"))
    # The PC's own install (the registry's uninstall entry) does not exist for tests. One
    # that faked a frozen version folder and marked it ready put its 2-byte stand-in
    # launcher into the person's installed app: seven times on Nov 11 2026, each repaired
    # by the app at its next start, and until then the installed Ducky could not open.
    try:
        from frontend import install_info

        monkeypatch.setattr(install_info, "_read_uninstall_entry", lambda: None)
    except Exception:
        pass
    try:
        from frontend.ui_web.known_projects import forget_cache

        forget_cache()
    except Exception:
        pass
    # The app's UEFN watcher never ends: a test of the start-up left one behind, and it read
    # this PC's processes inside every later test, also those that forbid it (a faked macOS).
    try:
        from frontend.ui_web.lag import uefn_watch

        monkeypatch.setattr(uefn_watch, "_started", True)
    except Exception:
        pass
    # Starting the MCP bridge in-process (frontend.launcher) marks the whole process
    # as the bridge; without this every later test would run as if it were one.
    monkeypatch.delenv("UEFN_DUCKY_MCP_BRIDGE", raising=False)
    monkeypatch.delenv("UEFN_DUCKY_PROCESS_ROLE", raising=False)  # process_role.set_role() sets both
    _reset_store_memos()
    yield
    _join_host_workers()
    _reset_store_memos()


def _join_host_workers(timeout: float = 5.0) -> None:
    """The plugin host's repair coordinator is a daemon thread kicked by store
    toggles. Left running past a test, it opened the *next* test's database and
    wrote settings into it. So did the account data key prefetch every sign-in,
    sign-out and switch starts (``data_crypto.prefetch``): its ``seal_pending`` ran
    in the next test's database as that test's account. Join them here;
    deliberately hung test fakes (``uefn-plugin-repair-<id>``) are not waited for."""
    import threading

    for t in threading.enumerate():
        if t is threading.current_thread():
            continue
        if t.name in ("uefn-plugins-repair", "appdata-maintenance", "search-index", "account-data-key"):
            if t.ident is None:
                continue
            t.join(timeout)
    # The usage-stats writer never ends: rows it still held went into the next test's
    # ducky.db (made at today's schema before that test's own first open, and holding
    # it open, which fails a Windows rename). Write them here, into this test's.
    # A test's leftover thread can be importing it right now: a half-loaded module has
    # no _write_pending yet, and no rows either.
    write_pending = getattr(sys.modules.get("frontend.usage_stats"), "_write_pending", None)
    if write_pending is not None:
        write_pending()


@pytest.fixture
def unrestricted_tools(_appdata_per_test):
    """Tests of tool routing opt out of strict mode in their isolated settings.

    Protection tests enable strict mode explicitly and exercise both modes.
    """
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    settings.ai_ignore_strict = False
    settings.save()


@pytest.fixture
def isolated_appdata(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """A per-test AppData root (``%LOCALAPPDATA%``) for tests that want their own."""
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("APPDATA", str(tmp_path / "Roaming"))
    for key, value in _xdg_env(tmp_path).items():
        monkeypatch.setenv(key, value)
    (tmp_path / "Roaming").mkdir(exist_ok=True)
    _reset_store_memos()
    return tmp_path
