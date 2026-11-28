"""Chats an older version stored per island merge into the one list in Rust
(``api/chats/merge.rs``) as ``chats/folders.py::merge_into_one_list`` does: rows and each
chat's folder move together, an island that can't move stays whole."""

from __future__ import annotations

import pytest

from backend.store.repos import chats

_LIST = "_no_project"


def _doc(conv_id: str, **fields) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


def _folder(fid: str, parent: str = "", order: float = 0.0) -> dict:
    return {"id": fid, "name": fid, "parent_id": parent, "sort_order": order, "group_hub_id": ""}


def test_islands_merge_into_the_one_list(rust_store) -> None:
    from frontend.ui_web.chats import store

    store._repo()  # the chats are imported before Rust is asked for them
    chats.folders_replace(_LIST, [_folder("here")])
    chats.conv_save(_LIST, _doc("x", sort_order=3.0), messages=None)
    chats.folders_replace("a_island", [_folder("fa"), _folder("fa2", "fa")])
    for doc in (_doc("c1", folder_id="fa2"), _doc("c2"), _doc("c3", folder_id="archive")):
        chats.conv_save("a_island", doc, messages=None)
        store._conversation_disk_dir("a_island", doc["id"]).mkdir(parents=True)
        (store._conversation_disk_dir("a_island", doc["id"]) / "note.txt").write_text(doc["id"])
    # Its folder clashes with one already in the list: this island stays where it is.
    chats.folders_replace("b_island", [_folder("here")])
    chats.conv_save("b_island", _doc("b1", folder_id="here"), messages=None)

    status, reply = rust_store.call("list_all_conversations")
    if status == 200 and reply.get("error") == "chats are not merged into one list yet":
        pytest.skip("this Ducky-Backend build is from before the merge")
    assert status == 200 and reply["ok"] is True, reply

    rows = {row["id"]: row for row in reply["result"]}
    assert sorted(rows) == ["c1", "c2", "c3", "x"]
    assert (rows["c1"]["folder_id"], rows["c2"]["folder_id"], rows["c3"]["folder_id"]) == ("fa2", "", "archive")
    assert rows["c2"]["sort_order"] == 4.0  # after what the list had (x at 3)
    folders = {row["id"]: row for row in chats.folders_get(_LIST)}
    assert (folders["fa"]["parent_id"], folders["fa"]["sort_order"], folders["fa2"]["parent_id"]) == ("", 4.0, "fa")
    for cid in ("c1", "c2", "c3"):
        assert (store._conversation_disk_dir(_LIST, cid) / "note.txt").read_text() == cid
        assert not store._conversation_disk_dir("a_island", cid).exists()
    assert [doc["id"] for doc in chats.conv_list("b_island", with_messages=False)] == ["b1"]
    assert [row["id"] for row in chats.folders_get("b_island")] == ["here"]
    # Once per start: the island left behind is not tried again on the next list.
    assert rust_store.call("list_all_conversations")[0] == 200
