"""panel_chats.messages: tool results are capped in a page and fetched whole on demand."""

from __future__ import annotations

import frontend.ui_web.panel_api  # noqa: F401 - initialize the mixin import cycle
from frontend.ui_web.panel_chats import messages


def test_a_long_tool_result_is_cut_with_its_size():
    big = "x" * (messages.TOOL_RESULT_CAP + 5)
    rows = [{"tool": {"result": big}}, {"tool": {"result": "short"}}, {"text": "hi"}]
    messages._cap_tool_results(rows)
    assert rows[0]["tool"]["resultTruncated"] and rows[0]["tool"]["resultBytes"] == len(big)
    assert len(rows[0]["tool"]["result"]) == messages.TOOL_RESULT_CAP
    assert rows[1] == {"tool": {"result": "short"}} and rows[2] == {"text": "hi"}


def _edit(size: int, path: str = "a.verse") -> dict:
    return {"path": path, "before": "b" * size, "after": "a" * size, "linesAdded": 3, "linesRemoved": 1, "kind": "write"}


def test_a_big_file_edit_travels_without_its_texts():
    """300 rows of one chat were 4.4 MB, 4.0 MB of it file texts no card shows until opened."""
    small, big = _edit(10), _edit(messages.FILE_EDIT_INLINE_CHARS)
    shared = _edit(messages.FILE_EDIT_INLINE_CHARS, "b.verse")
    rows = [
        {"tool": {"name": "t", "fileEdit": big}},
        {"tool": {"name": "t", "fileEdit": small}},
        {"tool": {"name": "t", "fileEdits": [shared, small], "fileEdit": shared}},
        {"tool": {"name": "t", "result": "r"}},
        {"text": "hi"},
    ]
    messages._trim_file_edits(rows)
    cut = rows[0]["tool"]["fileEdit"]
    assert cut == {"path": "a.verse", "before": "", "after": "", "linesAdded": 3, "linesRemoved": 1, "kind": "write",
                   "contentOmitted": True}
    assert big["before"]  # the stored edit itself is never changed
    assert rows[1]["tool"]["fileEdit"] is small and "contentOmitted" not in small
    many = rows[2]["tool"]["fileEdits"]
    assert many[0]["contentOmitted"] and many[0]["path"] == "b.verse" and many[1] is small
    assert rows[2]["tool"]["fileEdit"] is many[0]  # one copy under both names
    assert rows[3] == {"tool": {"name": "t", "result": "r"}} and rows[4] == {"text": "hi"}


