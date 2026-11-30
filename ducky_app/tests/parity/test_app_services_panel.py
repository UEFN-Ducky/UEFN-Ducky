"""App services against ``frontend/starter_llm_gateways.py`` (the first-run setup's state),
``frontend/remote_snapshot.py`` and ``frontend/support_dump.py``."""

from __future__ import annotations

import json
import re
from typing import Any

import pytest

from .parity_harness import check_same


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/app_services/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _plugin(root, name: str, manifest: Any) -> None:
    folder = root / name
    folder.mkdir(parents=True)
    text = manifest if isinstance(manifest, str) else json.dumps(manifest)
    (folder / "plugin.json").write_text(text, encoding="utf-8")


def _set_state(value: str, **extra: Any) -> None:
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    settings.first_run_setup = value
    for key, item in extra.items():
        setattr(settings, key, item)
    settings.save()


def test_gateways_and_bundle_read_the_same(rust_store, tmp_path, monkeypatch):
    from backend.uefn_plugins import store
    from frontend import starter_llm_gateways as starter

    root = tmp_path / "uefn_plugins"
    _plugin(root, "openai", {"id": "openai", "contributes": {"llm.providers": [{"id": "openai"}]}})
    _plugin(root, "Cursor", {"contributes": {"llm_coding_agents": ["cursor"]}})
    _plugin(root, "blender", {"contributes": {"llm_providers": []}})
    _plugin(root, "broken", "{nope")
    _plugin(root, "9bad", {"contributes": {"llm.providers": [1]}})
    _plugin(root, "meshy", [1, 2])
    (root / "empty").mkdir()
    monkeypatch.setattr(store, "appdata_uefn_plugins_dir", lambda: root)
    theirs = _probe(rust_store, "starter_plugins", root=str(root))
    assert theirs == {"gateway_ids": starter.installed_gateway_ids(), "plugins": starter.starter_plugins()}


@pytest.mark.parametrize("state", ["", "open", "open:ai", "open:bogus", "tour:3:chat-1", "tour:x:", "tour:2", "done"])
def test_setup_status_is_the_same(rust_store, python, state):
    _set_state(state, starter_llm_gateways_seeded=state != "")
    check_same(python, rust_store, "starter_setup_status")


def test_a_finished_tour_closes_the_same(rust_store, python):
    _set_state("tour:4:chat-9", walkthrough_completed={"first.run": True})
    check_same(python, rust_store, "starter_setup_status")


@pytest.mark.parametrize(("state", "step"), [
    ("open", "ai"), ("open:ai", "welcome"), ("open", "bogus"), ("open", ""), ("tour:1:c", "007"),
    ("tour:1:c", "x"), ("tour:1", "2"), ("done", "ai"), ("", "plugins"),
])
def test_setup_progress_is_saved_the_same(rust_store, python, state, step):
    from frontend.settings import PanelSettings

    _set_state(state)
    check_same(python, rust_store, "save_first_run_progress", step)
    after_both = PanelSettings.load().first_run_setup
    _set_state(state)
    python.call("save_first_run_progress", step)
    assert PanelSettings.load().first_run_setup == after_both


def _after() -> tuple[str, bool]:
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    return settings.first_run_setup, bool(settings.welcome_ducky_offered)


@pytest.mark.parametrize("offered", [False, True], ids=["new", "offered"])
@pytest.mark.parametrize("state", ["", "open", "open:ai", "tour:1:c", "done"])
def test_finish_setup_closes_the_same(rust_store, state, offered):
    from frontend import starter_llm_gateways as starter

    _set_state(state, welcome_ducky_offered=offered)
    theirs = starter.finish_setup()
    after_python = _after()
    _set_state(state, welcome_ducky_offered=offered)
    assert _probe(rust_store, "finish_setup") == {"ok": True, "make_welcome": theirs}
    assert _after() == after_python


def test_first_run_tour_starts_the_same(rust_store):
    from frontend import starter_llm_gateways as starter

    _set_state("done")
    starter.start_first_run_tour("chat-1")
    after_python = _after()
    _set_state("done")
    assert _probe(rust_store, "start_first_run_tour", chat_id="chat-1") == {"ok": True}
    assert _after() == after_python == ("tour:0:chat-1", False)


def test_welcome_ducky_says_the_same(rust_store):
    from frontend import starter_llm_gateways as starter

    assert _probe(rust_store, "welcome_ducky") == {"title": starter.WELCOME_DUCKY_TITLE, "text": starter.WELCOME_DUCKY_TEXT, "tours": list(starter.WELCOME_DUCKY_TOURS)}


def test_remote_snapshot_reads_the_same(rust_store, python, tmp_path):
    from frontend.remote_snapshot import remote_snapshot

    # An open project: with none, either side's change journal refuses the ledger read
    # ("No project selected."); the Python writer under test has no journal at all.
    island = tmp_path / "island"
    island.mkdir()
    _set_state("done", uefn_project_root=str(island))
    assert _probe(rust_store, "remote_snapshot") == remote_snapshot()
    python.call("create_conversation", "")
    assert _probe(rust_store, "remote_snapshot") == remote_snapshot()


def _dump_lines(text: str) -> list[str]:
    # The first line is the clock; the keys line differs on purpose (see support_dump.rs);
    # ducky.db's size on disk moves with each WAL checkpoint, between the two reads too.
    lines = [line for line in text.splitlines()[1:] if not line.startswith("Keys: ")]
    return [re.sub(r", \d+ KB$", ", N KB", line) if line.startswith("Database: ") else line for line in lines]


def test_support_dump_says_the_same(rust_store):
    from frontend import error_log
    from frontend.support_dump import format_support_dump

    error_log.record_error("tool", "it failed with Bearer secret-token sk-123456789")
    error_log.record_activity("panel", "opened settings")
    theirs = _probe(rust_store, "support_dump", max_chars=0)
    assert _dump_lines(theirs) == _dump_lines(format_support_dump(max_chars=0))
    assert "secret-token" not in theirs and "[redacted]" in theirs
    cut = _probe(rust_store, "support_dump", max_chars=300)
    assert len(cut) <= 300 and cut.endswith("… truncated — copy Log / Errors for the rest.")
