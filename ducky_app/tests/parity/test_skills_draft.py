"""The Skills studio's AI drafts (``draft_skill_pack``, ``draft_subskill``): the same
refusals from both backends before any model is called, and a model's answer read the
same way (``/__rs/skills/parse_draft`` against ``skill_pack_draft``'s parsers)."""

from __future__ import annotations

from typing import Any

import pytest

from frontend.ui_web import skill_pack_draft as py

from .parity_harness import plain


def _same(python: Any, rust: Any, method: str, *args: Any) -> Any:
    theirs, ours = python.call(method, *args), rust.call(method, *args)
    assert plain(ours) == plain(theirs), f"{method}{args}: rust {ours} != python {theirs}"
    return plain(theirs[1]["result"])


@pytest.mark.parametrize(
    "args",
    [("", "m"), ("  ", "m"), ("teach verse", ""), ("teach verse", "   ")],
)
def test_draft_skill_pack_refusals(python, rust_store, args) -> None:
    assert _same(python, rust_store, "draft_skill_pack", *args)["ok"] is False


@pytest.mark.parametrize(
    "args",
    [
        ("", "Label", "topic", "m"),
        ("pack", "", "topic", "m"),
        ("pack", "Label", "", "m"),
        ("pack", "Label", "topic", ""),
        # A provider given: Python asks for one before it looks the pack up.
        ("no-such-pack-anywhere", "Label", "topic", "claude-sonnet-5-5", "anthropic"),
    ],
)
def test_draft_subskill_refusals(python, rust_store, args) -> None:
    assert _same(python, rust_store, "draft_subskill", *args)["ok"] is False


def _rust_parse(rust: Any, text: str, fallback: str | None = None) -> dict:
    body = {"text": text} if fallback is None else {"text": text, "fallback_label": fallback}
    status, reply = rust.request("/__rs/skills/parse_draft", body)
    assert status == 200
    return reply


def _python_parse(text: str, fallback: str | None = None) -> dict:
    try:
        result = py._parse_draft(text) if fallback is None else py._parse_subskill_draft(text, fallback)
    except ValueError as e:  # JSONDecodeError's wording differs; only these texts are compared
        return {"ok": False, "error": str(e)}
    return {"ok": True, "result": result}


_DRAFTS = [
    '{"label": "Verse Pack", "description": "d", "core_markdown": "# Core\\nbody", "files": []}',
    '```json\n{"label": "Pack", "files": [{"id": "Team Play!!"}, {"id": "9lives", "label": "9 Lives"}, {}, 3, "x"]}\n```',
    '```\n{"label": " Spaced ", "core_markdown": "no heading", "files": [{"id": "a__b_", "markdown": "body"}]}\n```',
    '{"label": "N", "files": [{"id": "", "label": "Ünïcode Label"}, {"id": "ok_id", "description": "", "markdown": "# Has"}]}',
    '{"label": 5}',
    "[]",
    "{}",
]


@pytest.mark.parametrize("text", _DRAFTS)
def test_pack_drafts_parse_alike(rust_store, text) -> None:
    assert plain(_rust_parse(rust_store, text)) == plain(_python_parse(text))


@pytest.mark.parametrize(
    "text", ['{"id": "topic"}', '{"id": "x", "label": "Own"}', '{"label": ""}', '```json\n{"markdown": "deep"}\n```', '"just text"']
)
def test_subskill_drafts_parse_alike(rust_store, text) -> None:
    assert plain(_rust_parse(rust_store, text, "Fallback Label")) == plain(_python_parse(text, "Fallback Label"))


def test_bad_json_is_refused_on_both(rust_store) -> None:
    reply = _rust_parse(rust_store, "not json")
    assert reply["ok"] is False and reply["error"].startswith("Invalid JSON from model: ")
    with pytest.raises(ValueError):
        py._parse_draft("not json")
