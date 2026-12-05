"""The host's side of shared-space writes the Rust backend makes itself (workflows)."""

from __future__ import annotations

import re
from pathlib import Path

from backend.automations.test_workflow_owners import NO_RIGHTS, account_keys, fake, join, quiet, who  # noqa: F401 - fixtures
from backend.uefn_plugins.plugin_host import panel_methods

RUST = Path(__file__).resolve().parents[4] / "native_launcher/crates/backend/src"


def test_every_method_rust_sends_is_a_host_method() -> None:
    sent = set()
    for path in RUST.rglob("*.rs"):
        sent |= set(re.findall(r'host_call\(\s*"(\w+)"', path.read_text(encoding="utf-8")))
    assert {"space_write_begin", "space_write_end", "workflow_spaces", "space_sync_round"} <= sent
    assert sent <= set(panel_methods.METHODS)
    assert "workflow_space" not in panel_methods.METHODS


def test_a_space_write_is_checked_and_closed(fake, who) -> None:  # noqa: F811 - fixtures
    join(fake, who, "a@example.com")
    begun = panel_methods.call({"method": "space_write_begin", "args": {
        "space_id": "spaceT", "plugin": "ducky.automations", "kind": "doc", "key": "wf1", "actor": "agent", "ducky": "Dev"}})
    # The fake provider has no team engine: the older sync, no group.
    assert begun == {"ok": True, "group": None}
    assert panel_methods.space_write_end("spaceT", "ducky.automations", "doc", "wf1", None) == {"ok": True}
    assert panel_methods.space_write_begin("no/space", "ducky.automations", "doc", "wf1") == {
        "ok": False, "error": "unknown workflow owner: no/space"}
    assert panel_methods.space_sync_round("spaceT", force=True)["ok"] is True


def test_the_provider_answers_for_workflow_spaces(fake, who) -> None:  # noqa: F811 - fixtures
    join(fake, who, "b@example.com", editor=False)
    before = fake.refreshed
    out = panel_methods.workflow_spaces(refresh=True)
    assert fake.refreshed == before + 1
    assert out["ok"] is True and out["kindLabel"] == "space" and out["pausedLabel"] == fake.paused_label
    assert out["refusals"] == {"spaceT": NO_RIGHTS} and out["resetContents"] == {}
