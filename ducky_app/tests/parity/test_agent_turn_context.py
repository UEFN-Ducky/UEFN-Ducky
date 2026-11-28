"""The context meter's parts: both backends read a message as the same text, count its
images the same, and split a prompt block into the same rows (on the ``len / 3.2`` count;
the tokenizer's exact counts come with the BPE port)."""

from __future__ import annotations

import pytest

from frontend.ui_web import context_tokens

_MESSAGES = [
    {"role": "user", "content": "  make   a\n\tbridge " + "x" * 100, "attachments": [{"kind": "image"}, {"kind": " IMAGE"}, {"kind": "file"}]},
    {"role": "assistant", "content": "", "blocks": [{"type": "text", "text": "é"}, {"type": "tool_call", "id": "t", "name": "ping", "arguments": {}, "result": {"ok": True, "data": "pong"}}]},
    {"role": "assistant", "content": ["odd", 1]},
    {"role": "", "content": None},
    {"role": "user", "content": "   "},
]
_MARKDOWN = "intro line\n## Rules\n- one\r\n- two\n##Not a heading\n## \nlast\n\n## Skills\n"


@pytest.mark.parametrize("fmt", ["toon", "json"])
def test_meter_parts_read_the_same(rust_store, monkeypatch, fmt) -> None:
    monkeypatch.setattr(context_tokens, "_encoding_for_model", lambda model, provider: None)
    status, reply = rust_store.request("/__rs/agent/turn/context", {"messages": _MESSAGES, "markdown": _MARKDOWN, "fmt": fmt})
    assert status == 200, reply
    rows = []
    for n, message in enumerate(_MESSAGES):
        said = context_tokens._message_text(message, tool_result_format=fmt)
        rows.append({"text": said, "images": context_tokens._message_image_tokens(message),
                     "item": context_tokens._message_item(message, n, context_tokens.count_tokens(said))})
    assert reply["rows"] == rows
    assert reply["sections"] == context_tokens._split_sections(_MARKDOWN, model="", provider="", preamble_label="Preamble")
    assert reply["last_user"] == context_tokens._last_user_message(_MESSAGES)
