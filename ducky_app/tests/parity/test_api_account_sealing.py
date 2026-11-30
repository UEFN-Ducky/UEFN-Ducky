"""What the sealing pass does at a start in Rust (R7.2k): the rebuild a pass asked for,
one pass with no call, duckies still only in the settings, and a session-only login."""

from __future__ import annotations

import base64
import json
import time

import pytest

from backend.store import db
from backend.store.repos import chats, duckies
from backend.uefn_plugins import data_crypto, scopes

from .conftest import ADK, _forget_login
from .parity_harness import RustBackend, backend_exe, plain
from .test_api_account import _ACL, _ME, _SESSION
from .test_store_account_rows import _meta, _old_rows, _plain_left, _reset_everything

_KEY_PATH = "/api/v1/plugins/uefn-ducky/collect/account-data-key"


def _restart(rust_store, monkeypatch, **env) -> RustBackend:
    """The fixture's backend stopped and a new one started, with no handle of this
    process left on ducky.db (a rebuild waits while another process holds it)."""
    rust_store.close()
    for name, value in env.items():
        monkeypatch.setenv(name, value)
    db.reset_for_tests()
    return RustBackend(backend_exe())


def _until(done, seconds: float = 20) -> None:
    deadline = time.monotonic() + seconds
    while not done() and time.monotonic() < deadline:
        time.sleep(0.05)


def _sql(query: str, *args):
    return db.connect().execute(query, args).fetchall()


def test_a_start_rebuilds_ducky_db_when_a_pass_asked_for_it(rust_store, monkeypatch) -> None:
    _reset_everything()
    _old_rows()
    _sql("DELETE FROM messages WHERE conv_id='old-2'")  # free pages a rebuild drops
    before = db.data_fingerprint(db.connect())
    db.request_vacuum()
    marker = db.app_root() / db.VACUUM_PENDING_NAME
    assert marker.is_file()
    again = _restart(rust_store, monkeypatch)
    try:
        again.store("account_rows", "claimer")  # the backend's first open of the store
    finally:
        again.close()
    assert not marker.exists()
    assert db.data_fingerprint(db.connect()) == before and [tuple(row) for row in _sql("PRAGMA freelist_count")] == [(0,)]


def test_a_start_seals_the_plaintext_left_with_no_call(rust_store, account: str, monkeypatch) -> None:
    _reset_everything()
    _old_rows(account)
    assert len(_plain_left()) == 7
    again = _restart(rust_store, monkeypatch, DUCKY_TESTS_SEAL_AT_START="1")
    try:
        _until(lambda: _meta(f"rows_sealed:{account}") is not None)
    finally:
        again.close()
    assert _plain_left() == [] and _meta("rows_claimed_by") == account
    assert chats.conv_get("old-1", with_messages=True)["title"] == "Old pelican old-1"


_SETTINGS_DUCKIES = {
    "agent_profiles": [{"id": "pelican", "name": "Pelican"}, {"id": ""}, {"id": "pelican", "name": "twice"}, {"id": " heron ", "name": "Heron"}],
    "agent_profile_overrides": {"material-artist": {"name": "Harbour artist"}, "x": "not a patch"},
    "archived_agent_profile_ids": ["heron", "gull"],
    "hidden_bundled_agent_profile_ids": ["a", "b"],
}  # fmt: skip


def test_duckies_only_in_the_settings_reach_their_table_the_same(rust_store, account: str) -> None:
    from backend.store.importers import duckies as duckies_importer
    from backend.store.importers import phase1

    def imported(run) -> list:
        _reset_everything()
        _sql("DELETE FROM settings WHERE key IN ('agent_profile_overrides', 'hidden_bundled_agent_profile_ids')")
        _sql("DELETE FROM meta WHERE key='imported:duckies'")
        for key, value in _SETTINGS_DUCKIES.items():
            _sql("INSERT INTO settings(key, value, updated) VALUES (?, ?, 0)", key, json.dumps(value))
        run()
        rows = sorted((row["id"], row["kind"], row["data"], row["archived"]) for row in duckies.list_all())
        return plain([rows, json.loads(_meta("imported:duckies"))])

    def python() -> None:
        phase1.reset_for_tests()
        duckies_importer.ensure()

    theirs = imported(python)
    assert imported(lambda: rust_store.store("account_rows", "seal_pending", batch=2)) == theirs
    assert theirs[1] == {"custom": 2, "bundled_edits": 1, "archived": 2, "added": 4, "hidden_list_ignored": 2}
    assert [row[0] for row in theirs[0]] == ["gull", "heron", "material-artist", "pelican"]


@pytest.fixture
def settling(monkeypatch) -> None:
    """The Rust backend does what follows a sign-in (asked for before it starts)."""
    monkeypatch.setenv("DUCKY_TESTS_ACCOUNT_SETTLE", "1")


def test_a_session_only_login_reads_its_chats_once_the_key_is_fetched(settling, fake, rust_store, login, monkeypatch) -> None:
    fake.says({"email": "new@example.com", "userId": "u1"}, path=_ME)
    fake.says({"permissions": []}, path=_ACL)
    fake.says({"payload": {"key": base64.b64encode(ADK).decode(), "version": 1}}, path=_KEY_PATH)
    monkeypatch.setattr(data_crypto, "_fetch_adk", lambda: ADK)  # Python reads them with the same key
    login({"base_url": fake.url + "/", **_SESSION, "email": "old@example.com"})
    account = scopes.account_id_for(f"{fake.url}|new@example.com")
    _reset_everything()
    _old_rows(account)
    status, reply = rust_store.call("duckyos_get_status")
    assert status == 200 and reply["result"]["account"] == f"{fake.url}|new@example.com"
    _until(lambda: _meta(f"rows_sealed:{account}") is not None)
    _forget_login()
    # No device key: nothing is kept on disk, and Rust still opens the account's chats.
    assert not data_crypto._cache_path().exists() and _plain_left() == []
    assert [call["path"] for call in fake.calls].count(_KEY_PATH) == 1
    for conv_id in ("old-1", "old-2"):
        assert rust_store.store("chats", "messages_get", conv_id=conv_id) == plain(chats.messages_get(conv_id))
