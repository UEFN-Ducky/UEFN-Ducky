"""What a window keeps between runs: the side rails, the header buttons, each project's
editor tabs, the editor's per-tab state, and the methods a Remote View viewer may not call.
Each backend runs the same story from empty rows; the answers, the rows left in
``workspace_state`` and the events pushed must be the same."""

from __future__ import annotations

import json
from typing import Any

from .parity_harness import plain

_MARK = {"marker": 1}
_KEYS = ("dock:main", "dock:w2", "dock:_rails", "dock:_header")

_EDITOR = {
    "origin": "win-1",
    "openTabs": [
        {"id": "chat:c1", "kind": "chat", "name": " Chat ", "chatId": "c1", "duckyStyle": " cool "},
        {"id": "file:a", "kind": "file", "name": "a.verse", "path": "Content\\a.verse "},
        {"id": "bad", "kind": "other", "name": "n"},
        {"id": "chat:c2", "kind": "chat", "name": "no chat id"},
        {"id": "file:b", "kind": "file", "name": "b", "path": "b"},
        "not a tab",
    ],
    "layout": {
        "root": {"type": "split", "children": []},
        "groups": {"g1": {"tabIds": ["chat:c1", "file:a", "gone", 3], "activeTabId": "gone"}, "g2": {"tabIds": "x"}},
        "focusedGroupId": "nope",
    },
    "focusWindows": [
        {"tabIds": ["file:b", "file:c", "terminal:1", "nowhere"], "titles": {"file:c": "C!", "file:b": " "}, "birthTabId": "file:c",
         "layout": {"root": {}, "groups": {"g": {"tabIds": ["file:b"]}}}},
        {"tabIds": ["file:c"], "birthTabId": "file:c"},
        {"tabIds": []},
        "not a window",
    ],
    "focusedTabIds": ["chat:c1"],
}
_LEGACY = {"openTabs": [{"id": "file:x", "kind": "file", "name": "x", "path": "x"}], "focusedTabIds": ["file:x", "file:x", "gone"]}


def test_rails_header_and_editor_tabs_are_kept_the_same(rust_store, python, tmp_path, monkeypatch):
    from backend.store.repos import kv
    from frontend.settings import PanelSettings
    from frontend.ui_web.agent_turns import push
    from frontend.ui_web.chats.store import project_slug

    pushed: list[dict] = []
    monkeypatch.setattr(push, "push_ui_event", pushed.append)
    island = tmp_path / "Isle"
    island.mkdir()
    slug = project_slug(str(island))
    cursor = [0]

    def rust_events() -> list[dict]:
        # A marker ends the page, so a story that pushed nothing does not wait out a poll.
        assert rust_store.call("push_appearance_live", _MARK) == (200, {"ok": True, "result": None})
        _, page = rust_store.request(f"/__panel_events?since={cursor[0]}")
        cursor[0] = page["cursor"]
        return [event for event in page["events"] if event != page["events"][-1]]

    def set_root(root: str) -> None:
        s = PanelSettings.load()
        s.uefn_project_root = root
        s.save()

    def story(backend: Any) -> dict[str, Any]:
        for key in (*_KEYS, f"editor:{slug}", "editor:legacy"):
            kv.delete_doc("workspace_state", key)
        pushed.clear()
        rust_events()
        set_root("")
        call = lambda method, *args: plain(backend.call(method, *args))  # noqa: E731
        answers = [
            call("get_workspace_dock", "main"),
            call("get_header_visibility"),
            call("save_workspace_dock", {"window_id": " w2 ", "left": {"w": 200}}),
            call("save_workspace_dock", json.dumps({"snapshot": {"right": 1}, "window_id": ""})),
            call("save_workspace_dock", {}),
            call("save_workspace_dock", "  "),
            call("save_workspace_dock", {"window_id": "_rails", "left": True, "right": True}),
            call("save_workspace_dock", {"window_id": "_rails", "right": False}),
            call("save_workspace_dock", "[1]"),
            call("get_workspace_dock", " w2 "),
            call("get_workspace_dock", "w2"),
            call("get_workspace_dock", ""),
            call("get_workspace_dock", "_rails"),
            call("save_header_visibility", {"hidden": ["a", " ", 3, True], "applied": "x"}),
            call("get_header_visibility"),
            call("get_editor_workspace", ""),
            call("save_editor_workspace", _EDITOR),  # no project: nothing kept, still pushed
        ]
        set_root(str(island))
        answers += [
            call("get_editor_workspace", ""),
            call("save_editor_workspace", _EDITOR),
            call("get_editor_workspace", ""),
            call("get_editor_workspace", f"  {slug}  "),
            call("get_editor_workspace", "someone-else"),
            call("save_editor_workspace", {k: v for k, v in _EDITOR.items() if k != "origin"}),
        ]
        # Rows another version left: normalized on the way out.
        kv.set_doc("workspace_state", f"editor:{slug}", _EDITOR)
        kv.set_doc("workspace_state", "editor:legacy", _LEGACY)
        answers += [call("get_editor_workspace", ""), call("get_editor_workspace", "legacy")]
        docs = {key: kv.get_doc("workspace_state", key) for key in (*_KEYS, "editor:legacy")}
        # a Python call replayed from its golden ran on Rust too (the mirror): its events are there
        events = (list(pushed) if backend is python else []) + rust_events()
        set_root("")
        return {"answers": answers, "docs": docs, "events": events}

    theirs = story(python)
    ours = story(rust_store)
    for key in ("answers", "docs", "events"):
        assert ours[key] == theirs[key], key

    # What the story shows, on Python's answers.
    results = [answer[1].get("result") for answer in theirs["answers"]]
    assert results[9] == results[10] == {"left": {"w": 200}}  # the window id is trimmed
    assert results[11] == {"right": 1}
    assert results[12] == {"left": True, "right": False}
    assert results[14] == {"hidden": ["a", "3", "True"], "applied": []}
    assert theirs["answers"][8][1]["ok"] is False
    saved = results[19]
    assert [tab["id"] for tab in saved["openTabs"]] == ["chat:c1", "file:a"]
    assert saved["focusWindows"] == []
    assert saved["layout"]["groups"]["g1"] == {"id": "g1", "tabIds": ["chat:c1", "file:a"], "activeTabId": "file:a"}
    assert saved["layout"]["focusedGroupId"] == "g1"
    stored = results[23]
    assert stored["focusWindows"][0]["birthTabId"] == "file:c"
    assert stored["focusWindows"][0]["tabIds"] == ["file:b", "file:c", "terminal:1"]
    assert stored["focusWindows"][0]["titles"] == {"file:c": "C!"}
    assert len(stored["focusWindows"]) == 1
    assert results[24]["focusWindows"] == [{"birthTabId": "file:x", "tabIds": ["file:x"], "titles": {"file:x": "x"}}]
    assert theirs["events"] == [{"type": "editor_workspace_changed", "origin": "win-1"}] * 2


def test_remote_deny_list_and_editor_state(rust_store, python):
    from frontend.duckyos_account import OFF_PC_DENY, REMOTE_DENY
    from frontend.ui_web.verse_editor import editor_state_registry

    deny = plain(python.call("remote_deny_methods"))
    assert deny == [200, {"ok": True, "result": sorted(REMOTE_DENY | OFF_PC_DENY)}]
    assert plain(rust_store.call("remote_deny_methods")) == deny

    state = {"line": 3, "selection": [1, 2]}
    for path in ("Content/a.verse", "Content\\b.verse", ""):
        editor_state_registry.clear_state(None)
        rust_store.request("/__rs/agent_sync/clear_state", {})
        assert plain(python.call("report_editor_state", path, state)) == plain(rust_store.call("report_editor_state", path, state))
        _, ours = rust_store.request("/__rs/agent_sync/get_state", {"path": path})
        # Python's call replays from its golden: Rust keeps the state, as Python's registry did
        assert ours == (state if path else None), path
    editor_state_registry.clear_state(None)
    rust_store.request("/__rs/agent_sync/clear_state", {})
