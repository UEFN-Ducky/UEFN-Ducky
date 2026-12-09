"""``--runtime-smoke --mem-report``: what each enabled plugin adds to the plugin host's private
memory. Loads the host's own imports, then each plugin in turn (eagerly, as a Store enable does)
and prints the private-MB delta, biggest first. Windows only (``PrivateUsage``)."""

from __future__ import annotations

import os
import sys
from typing import IO


def run(out: IO[str] | None = None) -> int:
    # ponytail: source runs only (the repo root is on sys.path); frozen builds ship no tests.
    from tests.perf.test_process_budgets import private_mb

    out = out or sys.stdout
    pid = os.getpid()
    start = private_mb(pid)
    try:
        import numpy  # noqa: F401 — the host imports it first (sidecar.main)
    except ImportError:
        pass
    import backend.server  # noqa: F401
    import backend.tools  # noqa: F401
    from backend.uefn_plugins.plugin_host.loader import _load_enabled_plugin, _read_manifest
    from backend.uefn_plugins.store import appdata_uefn_plugins_dir, get_enabled_plugin_ids

    base = private_mb(pid)
    rows: list[tuple[str, float]] = [("(host imports)", base - start)]
    enabled = set(get_enabled_plugin_ids())
    root = appdata_uefn_plugins_dir()
    for child in sorted(root.iterdir()) if root.is_dir() else []:
        manifest = _read_manifest(child) if child.is_dir() else None
        plugin = str((manifest or {}).get("id") or child.name).strip().lower()
        if not manifest or plugin not in enabled:
            continue
        before = private_mb(pid)
        _load_enabled_plugin(plugin, child, manifest)
        rows.append((plugin, private_mb(pid) - before))
    for name, delta in sorted(rows, key=lambda row: -row[1]):
        out.write(f"{delta:8.1f} MB  {name}\n")
    out.write(f"{private_mb(pid):8.1f} MB  total private\n")
    out.flush()
    return 0
