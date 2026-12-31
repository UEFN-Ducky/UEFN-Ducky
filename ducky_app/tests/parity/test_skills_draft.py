"""The Skills studio's AI drafts (``draft_skill_pack``, ``draft_subskill``): the refusals
before any model is called, and how a model's answer is read (``/__rs/skills/parse_draft``).
The expected drafts are what Python's parsers gave before they went."""

from __future__ import annotations

from typing import Any

import pytest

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


def _parse(rust: Any, text: str, fallback: str | None = None) -> dict:
    body = {"text": text} if fallback is None else {"text": text, "fallback_label": fallback}
    status, reply = rust.request("/__rs/skills/parse_draft", body)
    assert status == 200
    return plain(reply)


def _pack(label: str, core: str, files: list[dict], description: str = "") -> dict:
    return {"ok": True, "result": {"label": label, "description": description or label, "core_markdown": core, "files": files}}


def _file(id_: str, label: str, markdown: str) -> dict:
    return {"id": id_, "label": label, "description": label, "markdown": markdown}


_DRAFTS = [
    ('{"label": "Verse Pack", "description": "d", "core_markdown": "# Core\\nbody", "files": []}',
     _pack("Verse Pack", "# Core\nbody", [], "d")),
    ('```json\n{"label": "Pack", "files": [{"id": "Team Play!!"}, {"id": "9lives", "label": "9 Lives"}, {}, 3, "x"]}\n```',
     _pack("Pack", "# Pack\n\nPack\n", [_file("team_play", "Team Play", "# Team Play"), _file("ref_9_lives", "9 Lives", "# 9 Lives"),
                                        _file("reference", "Reference", "# Reference")])),
    ('```\n{"label": " Spaced ", "core_markdown": "no heading", "files": [{"id": "a__b_", "markdown": "body"}]}\n```',
     _pack("Spaced", "# Spaced\n\nno heading", [_file("a_b", "A B", "# A B\n\nbody")])),
    ('{"label": "N", "files": [{"id": "", "label": "Ünïcode Label"}, {"id": "ok_id", "description": "", "markdown": "# Has"}]}',
     _pack("N", "# N\n\nN\n", [_file("ref__n_code_label", "Ünïcode Label", "# Ünïcode Label"), _file("ok_id", "Ok Id", "# Has")])),
    ('{"label": 5}', _pack("5", "# 5\n\n5\n", [])),
    ("[]", {"ok": False, "error": "Draft must be a JSON object"}),
    ("{}", {"ok": False, "error": "Draft missing label"}),
]


@pytest.mark.parametrize(("text", "draft"), _DRAFTS)
def test_pack_drafts_are_parsed(rust_store, text, draft) -> None:
    assert _parse(rust_store, text) == draft


@pytest.mark.parametrize(("text", "draft"), [
    ('{"id": "topic"}', {"ok": True, "result": _file("topic", "Fallback Label", "# Fallback Label")}),
    ('{"id": "x", "label": "Own"}', {"ok": True, "result": _file("x", "Own", "# Own")}),
    ('{"label": ""}', {"ok": True, "result": _file("fallback_label", "Fallback Label", "# Fallback Label")}),
    ('```json\n{"markdown": "deep"}\n```', {"ok": True, "result": _file("fallback_label", "Fallback Label", "# Fallback Label\n\ndeep")}),
    ('"just text"', {"ok": False, "error": "Draft must be a JSON object"}),
])
def test_subskill_drafts_are_parsed(rust_store, text, draft) -> None:
    assert _parse(rust_store, text, "Fallback Label") == draft


def test_bad_json_is_refused(rust_store) -> None:
    reply = _parse(rust_store, "not json")
    assert reply["ok"] is False and reply["error"].startswith("Invalid JSON from model: ")
