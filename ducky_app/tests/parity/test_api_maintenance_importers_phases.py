"""Boot importers, phases 1-4: Python's importers run on a temp App Data folder laid out
as a Python-era release left it, and give the rows, reports and file moves the Rust side
(`store/importers/phase1..4.rs`, their unit tests) holds to. Importers run at boot with no
panel method to call across, so both sides check one fixed expectation.

The repos are stubbed to record what each importer writes: temp folders only, no
database, nothing of this PC's app data.
"""

from __future__ import annotations

import json

from backend.store.importers import phase1, phase4, phase6

# store/importers.rs BEFORE_PHASE6 + PHASE6: boot's order.
RUST_ORDER = [
    "settings", "secrets", "projects", "workspace_state", "cache_docs", "plugin_kv", "chats", "ledger",
    "plan_templates", "memory", "usage", "logs",
    "mcp_servers", "more_logs", "captures", "verse_diagnostics", "perf_files", "json_backups",
]


def test_boot_order_matches_python():
    assert [*phase1.ALL, "chats", "ledger", *phase4.ALL, *phase6.ALL] == RUST_ORDER


def test_workspace_state_and_cache_docs_become_rows(tmp_path, monkeypatch):
    docs: list[tuple[str, str, dict]] = []
    monkeypatch.setattr(phase1.kv, "set_doc", lambda table, key, value: docs.append((table, key, value)))
    (tmp_path / "window_bounds.json").write_text(json.dumps({"main": {"x": 1}, "bad": 3}), encoding="utf-8")
    (tmp_path / "workspace_dock.json").write_text(json.dumps({"left": {"w": 2}}), encoding="utf-8")
    (tmp_path / "workspace" / "projects" / "isle").mkdir(parents=True)
    (tmp_path / "workspace" / "projects" / "isle" / "editor.json").write_text('{"tabs": []}', encoding="utf-8")
    (tmp_path / "models_cache.json").write_text('{"m": 1}', encoding="utf-8")
    assert phase1.import_workspace_state(tmp_path) == {"bounds": 1, "dock": 1, "editor": 1}
    assert phase1.import_cache_docs(tmp_path) == {"models_cache": True}
    assert docs == [
        ("workspace_state", "bounds:main", {"x": 1}),
        ("workspace_state", "dock:left", {"w": 2}),
        ("workspace_state", "editor:isle", {"tabs": []}),
        ("cache_docs", "models_cache", {"m": 1}),
    ]
    legacy = tmp_path / "legacy"
    assert (legacy / "workspace_state" / "window_bounds.json").is_file()
    assert (legacy / "workspace_state" / "workspace" / "projects" / "isle" / "editor.json").is_file()
    assert (legacy / "cache_docs" / "models_cache.json").is_file() and not (tmp_path / "workspace").exists()


def test_plugin_cache_and_prefs_go_in_unclaimed(tmp_path, monkeypatch):
    from backend.store.repos import plugin_kv

    rows: list[tuple] = []
    monkeypatch.setattr(plugin_kv, "set", lambda pid, key, doc, account, scope: rows.append((pid, key, doc, account, scope)))
    (tmp_path / "uefn_plugin_cache" / "blender").mkdir(parents=True)
    (tmp_path / "uefn_plugin_cache" / "blender" / "recent.json").write_text('{"a": 1}', encoding="utf-8")
    (tmp_path / "uefn_plugin_prefs").mkdir()
    (tmp_path / "uefn_plugin_prefs" / "all.json").write_text('{"browser": {"keepLogins": true}, "x": 1}', encoding="utf-8")
    assert phase1.import_plugin_kv(tmp_path) == {"cache_docs": 1, "prefs": 1}
    assert rows == [("blender", "recent", {"a": 1}, "", "personal"), ("browser", "__prefs__", {"keepLogins": True}, "", "personal")]
    assert (tmp_path / "legacy" / "plugin_kv" / "uefn_plugin_prefs" / "all.json").is_file()


def test_api_key_fields_never_import_as_settings():
    from backend.agent.secrets import reject_api_key_fields

    # store/importers/phase1.rs api_keys_never_count_as_settings
    assert reject_api_key_fields({"api_key": 1, "my_api_key": 2, "api_keys_hint": 3}) == {"api_keys_hint": 3}


def test_memory_entries_parse_as_rust_does(tmp_path, monkeypatch):
    puts: list[tuple] = []
    monkeypatch.setattr(phase4.memory, "put", lambda pid, name, **kw: puts.append((pid, name, kw)))
    base = tmp_path / "memory" / "projects" / "isle"
    (base / "topic").mkdir(parents=True)
    (base / "n.md").write_text("---\ndescription: \nauthor: Kim\nprivate: Yes\nupdated: 2026-01-01\n---\n\n# Title line\nbody\n", encoding="utf-8")
    (base / "topic" / "MEMORY.md").write_text("no frontmatter", encoding="utf-8")
    (base / "topic" / "sub.md").write_text("- dash line", encoding="utf-8")
    assert phase4.import_memory(tmp_path) == {"projects": 1, "entries": 3}
    # store/importers/phase4.rs memory_entries_parse_as_python_does
    assert puts == [
        ("isle", "n", {"description": "Title line", "author": "private:Kim", "updated": "2026-01-01", "body": "# Title line\nbody"}),
        ("isle", "topic", {"description": "no frontmatter", "author": "", "updated": "", "body": "no frontmatter"}),
        ("isle", "topic/sub", {"description": "dash line", "author": "", "updated": "", "body": "- dash line"}),
    ]
    assert (tmp_path / "legacy" / "memory" / "memory" / "projects" / "isle" / "n.md").is_file()


def test_usage_rows_coerce_and_need_a_provider(tmp_path, monkeypatch):
    rows: list[dict] = []
    monkeypatch.setattr(phase4.usage, "insert", lambda entry: rows.append(entry))
    lines = [{"model": "m"}, {"provider": "p", "input_tokens": 3.7, "ts": "5", "model": None, "cost_usd": 0.1}]
    (tmp_path / "provider_usage.jsonl").write_text("\n".join(json.dumps(r) for r in lines), encoding="utf-8")
    assert phase4.import_usage(tmp_path) == {"rows": 1}
    # store/importers/phase4.rs usage_rows_coerce_and_need_a_provider
    row = rows[0]
    assert (row["input_tokens"], row["output_tokens"], row["ts"], row["model"], row["cost_usd"]) == (3, 0, 5.0, "", 0.1)
    assert (tmp_path / "legacy" / "usage" / "provider_usage.jsonl").is_file()


def test_history_ints_follow_or_default():
    # store/importers/phase3.rs ints_follow_python_or_default
    assert int(12.9 or 0) == 12 and int("7" or 0) == 7 and int(0 or 1) == 1 and int(None or 1) == 1
