"""Kept for Store plugins: uefn-plugin-account's engine tests import these fixtures and helpers.

Workflows owned by Local or a shared space, with a fake spaces provider. The app's own checks of
them moved to Rust; this file keeps only what the plugin imports.
"""

from __future__ import annotations

import time
from typing import Any

import pytest

from backend.automations import shared, store
from backend.store.repos import plugin_data as repo
from backend.store.repos import workflows as runtime
from backend.uefn_plugins import scopes, spaces
from backend.uefn_plugins import test_scopes
from backend.uefn_plugins.test_scopes import FakeSpaces, _Who

# The account switcher and data keys of the plugin-data checks.
account_keys = test_scopes.account_keys
who = test_scopes.who

CRON = {"nodes": [{"id": "c", "type": "start.cron", "x": 0, "y": 0, "config": {"interval_seconds": 1}}], "edges": []}
NO_RIGHTS = "Only space editors can change these workflows."


class FakeWorkflowSpaces(FakeSpaces):
    def __init__(self) -> None:
        super().__init__()
        self.editors: dict[str, bool] = {}
        self.refreshed = 0

    def workflow_edit_refusal(self, account: str, space_id: str, label: str) -> str:
        return NO_RIGHTS

    def refresh_workflow_spaces(self) -> None:
        self.refreshed += 1
        account = scopes.account_id()
        for sid, label in self.spaces.items():
            repo.sync_put(account, sid, label=label, members=2)
            runtime.meta_put(account, sid, workflows_writable=self.editors.get(sid, True), web_slug=sid.lower())


@pytest.fixture
def fake(account_keys) -> FakeWorkflowSpaces:
    impl = FakeWorkflowSpaces()
    spaces.install_for_tests(impl)
    yield impl
    spaces.reset_for_tests()


@pytest.fixture(autouse=True)
def quiet(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(store, "_announce_graphs_changed", lambda: None)


def join(fake: FakeWorkflowSpaces, who: _Who, email: str, space: str = "spaceT", *, editor: bool = True) -> str:
    """Sign in as ``email`` with ``space`` on this PC, pulled once (its folder opens for writes)."""
    aid = who.be(email)
    fake.spaces[space] = "Alpha Studio" if space == "spaceT" else "Other Space"
    fake.editors[space] = editor
    shared.refresh_spaces()
    repo.sync_put(aid, space, synced_at=time.time())
    return aid


def owners_by_id() -> dict[str, dict[str, Any]]:
    return {o["id"]: o for o in shared.owners()["owners"]}
