"""Shared spaces from both backends (``plugins/spaces.rs``): a space's state, the plugins an
account switch restarts, and a purged copy. Skips until the backend serves
``/__rs/plugins/spaces/...``."""

from __future__ import annotations

import pytest

from backend.store.repos import plugin_data as repo
from backend.store.repos import plugin_kv
from backend.uefn_plugins import scopes, spaces


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/spaces/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/spaces yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


ROWS = {
    "fresh": {"label": "Team", "state": "ok", "synced_at": 0},
    "ok": {"label": "", "state": "ok", "synced_at": 5.0},
    "paused": {"label": "P", "state": "paused", "synced_at": 0},
    "lost": {"label": "L", "state": "lost", "synced_at": 5.0, "error": "access gone"},
    "reset": {"label": "R", "state": "reset", "synced_at": 5.0},
}


@pytest.mark.parametrize("locked", [False, True])
@pytest.mark.parametrize("provider", [False, True])
def test_a_space_reads_the_same_state(rust_store, monkeypatch, locked, provider) -> None:
    class Settles(spaces.Provider):
        def settle_lost(self, account: str, space_id: str) -> str:
            return ""

    monkeypatch.setattr(scopes, "_locked", lambda account: locked)
    monkeypatch.setattr(spaces, "has_provider", lambda: provider)
    monkeypatch.setattr(spaces, "provider", lambda: Settles())
    for space, row in ROWS.items():
        repo.sync_put("acct", space, **row)
    for space in (*ROWS, "never-seen"):
        mine = _rust(rust_store, "shared_scope", account="acct", space=space, locked=locked, has_provider=provider)
        assert mine == scopes.shared_scope("acct", space), space


def test_an_account_switch_restarts_the_same_plugins(rust_store, monkeypatch) -> None:
    import threading

    from backend.store.repos import folder_files
    from backend.uefn_plugins.plugin_host import events

    for account, plugin, space in (("a1", "board", "team1"), ("a1", "notes", "personal"), ("a2", "cards", "team2"), ("_local", "x", "team3")):
        repo.link_set(account, plugin, space)
    told: list = []
    # spaces' worker imports push_ui_event from events when it sends: the real one starts a
    # sender thread, which the inline Thread below would run forever
    monkeypatch.setattr(events, "push_ui_event", told.append)
    monkeypatch.setattr(threading, "Thread", lambda target, **kw: type("T", (), {"start": lambda self: target()})())
    monkeypatch.setattr("backend.uefn_plugins.store.get_enabled_plugin_ids", lambda: [])
    folders = sorted({lk["plugin_id"] for lk in folder_files.links() if lk["account_id"] != folder_files.LOCAL_ACCOUNT})
    for before, after in (("a1", "a2"), ("_local", "a1"), ("a2", "_local"), ("_local", "_local")):
        told.clear()
        spaces.on_account_change(before, after)
        python = told[0]["plugins"] if told else []
        assert _rust(rust_store, "account_change_plugins", before=before, after=after, folders=folders) == python, (before, after)


def test_a_purged_space_leaves_nothing_behind(rust_store) -> None:
    repo.sync_put("acct", "gone", label="G", state="lost", synced_at=1.0)
    repo.link_set("acct", "board", "gone")
    plugin_kv.set(account="acct", scope="gone", plugin_id="board", key="k", value=1)
    folder = scopes.scopes_root("acct") / "gone" / "board"
    folder.mkdir(parents=True)
    (folder / "f.txt").write_text("x")
    assert _rust(rust_store, "purge_space", account="acct", space="gone") is None
    assert repo.links("acct") == {} and not folder.parent.exists()
    assert plugin_kv.keys(account="acct", scope="gone", plugin_id="board", prefix="") == []
    assert repo.sync_get("acct", "gone")["state"] == "ok"  # the row went: a fresh space reads ok
