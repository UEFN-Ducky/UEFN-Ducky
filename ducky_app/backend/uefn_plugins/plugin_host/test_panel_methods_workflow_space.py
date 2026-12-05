"""The host's side of shared-space workflows: every op Rust's workflow store sends it."""

from __future__ import annotations

import re
from pathlib import Path

from backend.automations import owned
from backend.automations.test_workflow_owners import account_keys, fake, join, quiet, who  # noqa: F401 - fixtures
from backend.uefn_plugins.plugin_host import panel_methods

RUST = Path(__file__).resolve().parents[4] / "native_launcher/crates/backend/src"


def test_every_op_rust_sends_is_answered() -> None:
    sent = set()
    for path in RUST.rglob("*.rs"):
        sent |= set(re.findall(r'in_space\("(\w+)"', path.read_text(encoding="utf-8")))
    handled = set(re.findall(r'op == "(\w+)"', Path(panel_methods.__file__).read_text(encoding="utf-8")))
    assert sent == {"owners", "sync", "save", "folders", "delete", "copy", "copy_folder"} and sent <= handled
    assert panel_methods.workflow_space("nope") == {"ok": False, "error": "unknown workflow space op: nope"}


def test_a_space_save_folder_copy_and_delete(fake, who) -> None:  # noqa: F811 - fixtures
    join(fake, who, "a@example.com")
    saved = panel_methods.call({"method": "workflow_space", "args": {"op": "save", "args": {
        "doc": {"name": "Team flow", "folder": "Plays"}, "owner": "spaceT"}}})
    assert saved["ok"] is True
    wf = saved["workflow"]
    assert (wf["owner"]["id"], wf["run_here"], wf["folder"]) == ("spaceT", True, "Plays")
    owners = {o["id"]: o for o in panel_methods.workflow_space("owners", {"refresh": True})["owners"]}
    assert owners["spaceT"]["label"] == "Alpha Studio"
    assert panel_methods.workflow_space("folders", {"owner": "spaceT", "paths": ["Plays", "Later"]}) == {"ok": True}
    assert owned.folders(owned.scope_for("spaceT")) == ["Plays", "Later"]
    copied = panel_methods.workflow_space("copy", {"workflow_id": wf["id"], "owner": "local"})
    assert copied["ok"] is True and copied["workflow"]["owner"]["id"] == "local"
    code = {"nodes": [{"id": "c", "type": "code.js", "x": 0, "y": 0, "config": {}}], "edges": []}
    refused = panel_methods.workflow_space("save", {"doc": {"id": wf["id"], "graph": code}, "owner": "spaceT"})
    assert refused == {"ok": False, "error": "Custom code runs in Local workflows for now."}
    assert panel_methods.workflow_space("delete", {"workflow_id": wf["id"]}) == {"ok": True, "deleted": True}
    assert panel_methods.workflow_space("copy", {"workflow_id": wf["id"], "owner": "local"}) == {
        "ok": False, "error": "workflow not found"}


def test_a_member_who_cannot_edit_is_refused(fake, who) -> None:  # noqa: F811 - fixtures
    join(fake, who, "b@example.com", editor=False)
    out = panel_methods.workflow_space("save", {"doc": {"name": "x"}, "owner": "spaceT"})
    assert out == {"ok": False, "error": "Only space editors can change these workflows."}
