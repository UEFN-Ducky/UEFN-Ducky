"""The context meter's parts: both backends count the same tokens (tiktoken's encodings),
read a message as the same text, count its images the same, and split a prompt block into
the same rows."""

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
def test_meter_parts_read_the_same(rust_store, fmt) -> None:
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


_TEXTS = ["", "hello world", "  indented\n\tcode() { return 1; }", "é ü 日本語 🦆 emoji", "x" * 5000,
          '{"ok": true, "data": [1, 2.5, null]}', "word " * 300]
_MODELS = [("", ""), ("claude-opus-5-5", "anthropic"), ("gpt-4o", "openai"), ("gpt-4", ""), ("o3-mini", ""),
           ("text-davinci-003", "openai"), ("llama3", "ollama"), ("made-up", "openai")]


@pytest.mark.parametrize(("model", "provider"), _MODELS)
def test_token_counts_match_tiktoken(rust_store, model, provider) -> None:
    status, reply = rust_store.request("/__rs/agent/turn/tokens", {"texts": _TEXTS, "model": model, "provider": provider})
    assert status == 200 and reply["counts"] == [context_tokens.count_tokens(t, model, provider) for t in _TEXTS]
