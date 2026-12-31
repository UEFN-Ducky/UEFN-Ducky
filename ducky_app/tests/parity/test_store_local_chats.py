"""Chats made signed out, as the account that signs in sees them: listed, taken, deleted
(``store/local_chats.rs``). Python's store reads back what the move left behind."""

from __future__ import annotations

import copy

import pytest

from backend.store.repos import chats, duckies
from backend.uefn_plugins import data_crypto

from .conftest import LOGIN
from .parity_harness import plain
from .test_store_chat_messages import _ALL, _payloads
from .test_store_chats import _doc, _sql

_CHATS = {
    "hub": {"folder_id": "team", "updated": 5.0, "title": "Build team é"},
    "seat-1": {"folder_id": "team", "parent_conv_id": "hub", "updated": 6.0},
    "seat-2": {"folder_id": "sub", "parent_conv_id": "hub", "updated": 7.0},
    "alone": {"folder_id": "work", "updated": 9.0},
    "child": {"folder_id": "work", "parent_conv_id": "alone", "updated": 3.0},
    "arch": {"folder_id": "archive", "updated": 4.0},
}


def _world() -> None:
    """Signed out: a group of three, a chat with a sub-agent chat, an archived chat."""
    for name, fields in _CHATS.items():
        chats.conv_save("p1", _doc(name, **fields), messages=copy.deepcopy(_ALL))
    chats.folders_replace("p1", [
        {"id": "archive", "name": "Archive"},
        {"id": "team", "name": "Build team", "group_hub_id": "hub", "sort_order": 2.0},
        {"id": "sub", "name": "Helpers é", "parent_id": "team"},
        {"id": "work", "name": "Work"},
    ])


@pytest.fixture
def signed_in(rust_store, login) -> str:
    """The world made signed out, then a sign-in with the data key on this PC."""
    _world()
    account = login(LOGIN)
    assert data_crypto.adk(account)
    return account


def _waiting(rust_store) -> list:
    return [row["id"] for row in rust_store.store("local_chats", "waiting")]


def _moved_whole(rust_store, account: str, names) -> None:
    for name in names:
        assert _sql("SELECT DISTINCT account_id FROM messages WHERE conv_id=?", name) == [(account,)]
        assert chats.messages_get(name) == _ALL and _payloads(name)
        got = rust_store.store("chats", "conv_get", conv_id=name, with_messages=True)
        assert got == plain(chats.conv_get(name)) and got["messages"] == plain(_ALL)
        assert got["title"] == _CHATS[name].get("title", "Chat é")
    assert rust_store.store("chats", "folders_get", project_id="p1") == plain(chats.folders_get("p1"))


def test_signed_out_nothing_waits(rust_store, login) -> None:
    _world()
    assert rust_store.store("local_chats", "waiting") == []
    assert rust_store.store("local_chats", "adopt") == {"moved": [], "failed": []}
    assert rust_store.store("local_chats", "remove", conv_ids=["hub"]) == []
    assert len(chats.conv_list("p1")) == len(_CHATS)


def test_they_are_listed_and_move_whole(rust_store, signed_in) -> None:
    # Newest first; archived ones left out; a group is as new as its newest chat.
    assert rust_store.store("local_chats", "waiting") == [
        {"id": "alone", "title": "Chat é", "updated": 9.0, "chats": 2, "group": False},
        {"id": "hub", "title": "Build team é", "updated": 7.0, "chats": 3, "group": True},
    ]
    assert chats.conv_list("p1") == []

    out = rust_store.store("local_chats", "adopt", conv_ids=["seat-2"])  # any chat of the group brings the group
    assert sorted(out["moved"]) == ["hub", "seat-1", "seat-2"] and out["failed"] == []
    _moved_whole(rust_store, signed_in, ["hub", "seat-1", "seat-2"])
    mine = {f["id"]: f for f in chats.folders_get("p1")}
    assert (mine["team"]["name"], mine["team"]["group_hub_id"], mine["team"]["sort_order"]) == ("Build team", "hub", 2.0)
    assert (mine["sub"]["name"], mine["sub"]["parent_id"]) == ("Helpers é", "team")
    assert _waiting(rust_store) == ["alone"]

    out = rust_store.store("local_chats", "adopt", conv_ids=["child", "arch"])  # a sub-agent chat brings its parent
    assert sorted(out["moved"]) == ["alone", "arch", "child"]
    _moved_whole(rust_store, signed_in, _CHATS)
    assert _waiting(rust_store) == []
    # Nothing is left under this PC's own key but its Archive folder; no payload is orphaned.
    assert _sql("SELECT count(*) FROM conversations WHERE account_id='_local'") == [(0,)]
    assert _sql("SELECT id FROM folders WHERE account_id='_local'") == [("archive",)]
    assert _sql(
        "SELECT count(*) FROM message_parts p WHERE NOT EXISTS (SELECT 1 FROM message_part_refs r WHERE r.hash = p.hash)"
    ) == [(0,)]
    # A moved chat saves like any chat of the account, from either backend.
    more = [*_ALL, {"role": "user", "text": "and the lighthouse?", "ts": 9.0}]
    assert not rust_store.store("chats", "conv_save", project_id="p1", doc=_doc("hub"), messages=more).get("skipped")
    assert not chats.conv_save("p1", _doc("alone"), messages=copy.deepcopy(more)).get("skipped")
    assert chats.messages_get("hub") == more == chats.messages_get("alone")


def test_a_shared_folder_stays_for_the_chat_that_stays(rust_store, login) -> None:
    for name in ("one", "two"):
        chats.conv_save("p1", _doc(name, folder_id="work"), messages=[])
    chats.folders_replace("p1", [{"id": "work", "name": "Work"}])
    account = login(LOGIN)
    assert data_crypto.adk(account)
    assert rust_store.store("local_chats", "adopt", conv_ids=["one"])["moved"] == ["one"]
    owners = "SELECT account_id FROM folders WHERE id='work' ORDER BY account_id"
    assert _sql(owners) == sorted([("_local",), (account,)])
    assert rust_store.store("local_chats", "adopt", conv_ids=["two"])["moved"] == ["two"]
    assert _sql(owners) == [(account,)]


def test_taking_everything_brings_the_archived_ones_too(rust_store, signed_in) -> None:
    out = rust_store.store("local_chats", "adopt")
    assert sorted(out["moved"]) == sorted(_CHATS) and out["failed"] == []
    assert rust_store.store("local_chats", "adopt") == {"moved": [], "failed": []} and _waiting(rust_store) == []
    _moved_whole(rust_store, signed_in, _CHATS)
    assert chats.conv_get("arch", with_messages=False)["folder_id"] == "archive"


def test_deleting_one_removes_it_for_good(rust_store, signed_in) -> None:
    gone = rust_store.store("local_chats", "remove", conv_ids=["seat-1"])
    assert sorted(gone) == [["hub", "p1"], ["seat-1", "p1"], ["seat-2", "p1"]]
    assert _waiting(rust_store) == ["alone"]
    left = {"alone", "child", "arch"}
    assert {i for (i,) in _sql("SELECT id FROM conversations")} == left
    assert {c for (c,) in _sql("SELECT DISTINCT conv_id FROM messages")} == left
    assert {i for (i,) in _sql("SELECT id FROM folders")} == {"archive", "work"}
    # A turn still holding a deleted chat never brings it back.
    assert chats.conv_save("p1", _doc("hub"), messages=[]).get("skipped") == 1
    assert rust_store.store("chats", "conv_save", project_id="p1", doc=_doc("hub"), messages=[]).get("skipped") == 1


def test_a_row_no_read_could_open_goes_along(rust_store, login) -> None:
    chats.conv_save("p1", _doc("odd"), messages=copy.deepcopy(_ALL))
    _sql("UPDATE messages SET body='not json' WHERE conv_id=? AND seq=0", "odd")
    chats._opened_forget("odd")
    account = login(LOGIN)
    assert data_crypto.adk(account)
    assert rust_store.store("local_chats", "adopt", conv_ids=["odd"])["moved"] == ["odd"]
    assert chats.messages_get("odd") == _ALL[1:]
    assert rust_store.store("chats", "messages_get", conv_id="odd") == plain(_ALL[1:])
    (body,) = _sql("SELECT body FROM messages WHERE conv_id=? AND seq=0", "odd")[0]
    assert data_crypto.open_text(body, account) == "not json"


def test_the_chats_own_ducky_comes_along_as_a_copy(rust_store, login) -> None:
    duckies.save("my-ducky", "custom", {"name": "Harbour pilot", "system_prompt": "pelican harbour"})
    chats.conv_save("p1", _doc("with-ducky", profile_id="my-ducky"), messages=[])
    account = login(LOGIN)
    assert data_crypto.adk(account) and duckies.get("my-ducky") is None
    assert rust_store.store("local_chats", "adopt", conv_ids=["with-ducky"])["moved"] == ["with-ducky"]
    mine = duckies.get("my-ducky")
    assert mine["kind"] == "custom" and mine["data"] == {"name": "Harbour pilot", "system_prompt": "pelican harbour"}
    assert rust_store.store("duckies", "get", ducky_id="my-ducky")["data"] == mine["data"]
    assert _sql("SELECT count(*) FROM duckies WHERE ducky_id='my-ducky'") == [(2,)]  # a copy: this PC keeps its own
