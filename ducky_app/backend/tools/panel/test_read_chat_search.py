"""ducky_read_chat finds an earlier detail: a search of the whole chat, and paging back."""
from __future__ import annotations

import json
from types import SimpleNamespace

from backend.tools.panel import ducky_panel as panel


def _chat(n: int) -> SimpleNamespace:
    messages = [{"role": "user", "content": f"message {i}", "ts": float(i)} for i in range(n)]
    messages[3] = {"role": "assistant", "content": "", "ts": 3.0, "blocks": [
        {"type": "text", "text": "reading"},
        {"type": "tool_call", "name": "workspace_read_file", "status": "success", "arguments": {"path": "a.py"},
         "result": {"ok": True, "data": "x" * 900 + "SECRET_42 tail"}},
    ]}
    return SimpleNamespace(id="c1", title="T", folder_id="", messages=messages)


def _read(monkeypatch, chat: SimpleNamespace, **kw) -> dict:
    monkeypatch.setattr(panel, "_resolve_project_root_arg", lambda project: "")
    monkeypatch.setattr(panel, "load_conversation", lambda conv_id, project_root="": chat)
    return json.loads(panel.ducky_read_chat("c1", **kw))


def test_the_default_answer_is_the_newest_messages_as_before(monkeypatch):
    out = _read(monkeypatch, _chat(100))
    assert set(out) == {"id", "title", "folder_id", "messages"} and len(out["messages"]) == 80
    assert out["messages"][-1] == {"role": "user", "content": "message 99", "ts": 99.0}


def test_a_search_finds_a_tool_result_far_back_and_paging_reads_around_it(monkeypatch):
    chat = _chat(500)
    out = _read(monkeypatch, chat, query="secret_42")
    assert out["total"] == 500 and out["searched_to"] == 0
    [hit] = out["hits"]
    assert (hit["index"], hit["role"], hit["where"]) == (3, "tool", "tool workspace_read_file result")
    assert hit["snippet"].startswith("…") and hit["snippet"].endswith("SECRET_42 tail")
    rows = _read(monkeypatch, chat, before=5)["messages"]
    assert [r["index"] for r in rows] == [0, 1, 2, 3, 4]
    tool = next(r for r in rows if r["role"] == "tool")
    assert tool["arguments"] == '{"path": "a.py"}' and tool["result"].endswith("SECRET_42 tail")


def test_a_search_stops_at_thirty_hits_and_says_where_to_go_on(monkeypatch):
    out = _read(monkeypatch, _chat(100), query="MESSAGE")
    assert len(out["hits"]) == 30 and out["hits"][0]["index"] == 99
    assert out["searched_to"] == 70  # message 69 and older are left: search on with before=70
