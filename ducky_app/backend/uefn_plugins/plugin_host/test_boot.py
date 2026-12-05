"""A plugin register() that re-enters the host must not deadlock the first load.

unity-mcp did exactly that: register() -> set_mcp_server_enabled ->
PanelSettings.save() -> validate() -> contributed_coding_agents() ->
get_contributions() -> ensure_plugins_loaded() -> wait on its own load pass.
_LOADED never flipped, so gateways, models, MCP rows and Store toggles all sat
in "plugins loading" forever.
"""

from __future__ import annotations

import json
import tempfile
import threading
from pathlib import Path
from unittest.mock import patch

from backend.uefn_plugins.plugin_host import boot, lifecycle, loader, state


def _write_plugin(root: Path, pid: str, backend_src: str) -> None:
    plugin = root / pid
    (plugin / "backend").mkdir(parents=True)
    (plugin / "plugin.json").write_text(
        json.dumps({"id": pid, "kind": "plugin", "version": 1, "label": pid}),
        encoding="utf-8",
    )
    (plugin / "backend" / "__init__.py").write_text(backend_src, encoding="utf-8")


def test_reentrant_register_does_not_deadlock_first_load() -> None:
    src = (
        "def register(api):\n"
        "    from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded\n"
        "    from backend.uefn_plugins.plugin_host.ui_registry import get_contributions\n"
        "    ensure_plugins_loaded()\n"
        "    get_contributions()\n"
    )
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        _write_plugin(root, "reenter", src)
        with (
            patch.object(boot, "appdata_uefn_plugins_dir", lambda: root),
            patch.object(boot, "get_enabled_plugin_ids", lambda: ["reenter"]),
            patch.object(lifecycle, "appdata_uefn_plugins_dir", lambda: root),
            patch.object(lifecycle, "get_enabled_plugin_ids", lambda: ["reenter"]),
            patch.object(boot, "_LOADED", False),
            patch.object(boot, "_UI_READY", False),
            patch.object(boot, "_LOAD_DONE", threading.Event()),
            patch.object(boot, "_LOAD_THREAD", None),
            patch.object(loader, "_REGISTER_TIMEOUT_SEC", 5.0),
            # A real load records the plugin: put the registries back for later tests.
            patch.dict(state._LOADED_SIGNATURE),
        ):
            try:
                assert boot.ensure_plugins_loaded(timeout=20.0) is True
                assert boot.plugins_ready() is True
            finally:
                state._REGISTERED.discard("reenter")


def test_boot_trace_names_the_slowest_plugin() -> None:
    """plugins_load took 2-8 s a start (46 s once) and only its total was on record."""
    import time

    from frontend import perf_trace

    traced: list[dict] = []
    ids = ["quickone", "slowone"]
    # An earlier test's load thread can trace its own plugins_load late, into this patch.
    def ours(row: dict) -> bool:
        return row["name"] == "plugins_load" and "slowone" in row.get("slowest", {})

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        _write_plugin(root, "quickone", "def register(api):\n    pass\n")
        _write_plugin(root, "slowone", "def register(api):\n    import time\n    time.sleep(1.5)\n")
        with (
            patch.object(boot, "appdata_uefn_plugins_dir", lambda: root),
            patch.object(boot, "get_enabled_plugin_ids", lambda: ids),
            patch.object(lifecycle, "appdata_uefn_plugins_dir", lambda: root),
            patch.object(lifecycle, "get_enabled_plugin_ids", lambda: ids),
            patch.object(boot, "_LOADED", False),
            patch.object(boot, "_UI_READY", False),
            patch.object(boot, "_LOAD_DONE", threading.Event()),
            patch.object(boot, "_LOAD_THREAD", None),
            patch.object(loader, "_REGISTER_TIMEOUT_SEC", 5.0),
            patch.dict(state._LOADED_SIGNATURE),
            patch.dict(loader.REGISTER_MS, clear=True),
            patch.dict(boot._PHASE_MS, clear=True),
            patch.object(perf_trace, "ensure_started", lambda: None),
            patch.object(perf_trace, "trace", lambda kind, name="", duration_ms=0.0, **meta: traced.append(
                {"kind": kind, "name": name, "duration_ms": duration_ms, **meta})),
        ):
            try:
                assert boot.ensure_plugins_loaded(timeout=20.0) is True
                deadline = time.monotonic() + 5  # the trace is written just after the load is marked done
                while not any(ours(t) for t in traced) and time.monotonic() < deadline:
                    time.sleep(0.01)
            finally:
                state._REGISTERED.difference_update(ids)
    row = next(t for t in traced if ours(t))
    assert list(row["slowest"]) == ["slowone", "quickone"]
    assert row["slowest"]["slowone"] >= 1500 > row["slowest"]["quickone"]
    assert row["register_ms"] >= 1500 and row["import_ms"] >= 0
    assert row["duration_ms"] >= row["register_ms"]


def test_ensure_plugins_loaded_returns_immediately_inside_load_thread() -> None:
    seen: list[bool] = []

    def _worker() -> None:
        boot._LOAD_THREAD_STATE.in_load = True
        try:
            seen.append(boot.in_plugin_load_thread())
            # Would block forever on _LOAD_DONE without the re-entrancy guard.
            seen.append(boot.ensure_plugins_loaded())
        finally:
            boot._LOAD_THREAD_STATE.in_load = False

    with (
        patch.object(boot, "_LOADED", False),
        patch.object(boot, "_LOAD_DONE", threading.Event()),
    ):
        thread = threading.Thread(target=_worker, daemon=True)
        thread.start()
        thread.join(timeout=5.0)

    assert not thread.is_alive(), "ensure_plugins_loaded blocked inside the load thread"
    assert seen == [True, False]
