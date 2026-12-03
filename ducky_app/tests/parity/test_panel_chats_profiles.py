"""``panel_chats/profiles.rs`` against ``panel_chats/profiles.py``: the same Duckies-library
script, run by each backend on a fresh duckies table, answers the same at every step and
renames the same chats. Skips until the backend serves the profile methods."""

from __future__ import annotations

import json
import re

import pytest

from backend.store import db
from backend.store.repos import chats
from frontend import agent_profiles

_LIST = "_no_project"
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def _script() -> list[tuple]:
    first, second = (t["id"] for t in agent_profiles.list_bundled_agent_profile_templates()[:2])
    return [
        ("list_agent_profiles",),
        ("save_agent_profile", {"id": "mine", "name": "Mine", "favorite_models": ["m1", "m1", "m2"]}),
        ("save_agent_profile", {"id": "mine", "name": "Yours"}),  # renames "Mine 2", not "Search lead"
        ("save_agent_profile", {"id": first}),
        ("save_agent_profile", "not an object"),
        ("save_agent_profile_override", first, {"name": "Renamed", "bogus": 1, "favorite_models": ["a", "a"]}),
        ("save_agent_profile_override", "nope", {}),
        ("save_agent_profile_override", first, "not an object"),
        ("duplicate_agent_profile", first),
        ("duplicate_agent_profile", "nope"),
        ("archive_agent_profile", "mine"),
        ("archive_agent_profile", "mine"),
        ("archive_agent_profile", ""),
        ("archive_agent_profile", "nope"),
        ("unarchive_agent_profile", "mine"),
        ("unarchive_agent_profile", "mine"),
        ("delete_agent_profile", second),  # a shipped ducky goes to Archive first
        ("list_agent_profiles",),
        ("delete_agent_profile", second),
        ("delete_agent_profile", "mine"),
        ("delete_agent_profile", "nope"),
        ("delete_agent_profile", ""),
        ("list_agent_profiles",),
    ]


def _fresh() -> None:
    from frontend.ui_web.chats import store

    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("DELETE FROM duckies")
    store._repo()
    for cid, name in (("seat", "Mine 2"), ("lead", "Search lead"), ("other", "Mine")):
        chat = {"id": cid, "title": cid, "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0,
                "profile_id": "mine" if cid != "other" else "someone", "ducky_name": name}
        chats.conv_save(_LIST, chat, messages=None)


def _run(call) -> list:
    out = []
    for method, *args in _script():
        answer = json.loads(_UUID.sub("UUID", json.dumps(call(method, *args))))
        out.append((method, args, answer))
    names = {cid: (chats.conv_get(cid, with_messages=False) or {}).get("ducky_name") for cid in ("seat", "lead", "other")}
    return out + [names]


def test_the_duckies_library_answers_alike(rust_store, python) -> None:
    status, _ = rust_store.call("list_agent_profiles")
    if status == 404:
        pytest.skip("Ducky-Backend does not serve list_agent_profiles yet")
    # Rust first: a replayed Python call runs on Rust too, after Rust's own run. The chat
    # names Python left are its recorded ones once it has no profile methods.
    _fresh()
    ours = _run(rust_store.call)
    _fresh()
    theirs = _run(python.call)
    theirs[-1] = python.after("list_agent_profiles", lambda: theirs[-1])
    for step, (a, b) in enumerate(zip(ours, theirs)):
        assert a == b, f"step {step}: {_script()[step] if step < len(_script()) else 'chat names'}"
    assert theirs[-1] == {"seat": "Yours 2", "lead": "Search lead", "other": "Mine"}
